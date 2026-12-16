use super::{Button, Phase, SessionMode, View};
use windows::core::w;
use windows::Win32::Foundation::{COLORREF, RECT};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateFontW, CreateRoundRectRgn,
    CreateSolidBrush, DeleteDC, DeleteObject, DrawTextW, ExtSelectClipRgn, FillRect, FillRgn,
    GetClipBox, RestoreDC, SaveDC, SelectObject, SetBkMode, SetTextColor, SetViewportOrgEx,
    CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CLR_INVALID, DEFAULT_CHARSET, DEFAULT_PITCH, DT_CALCRECT, DT_CENTER,
    DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, FW_NORMAL, FW_SEMIBOLD,
    HBRUSH, HDC, HGDIOBJ, HRGN, NULLREGION, OUT_DEFAULT_PRECIS, RGN_AND, RGN_ERROR, SRCCOPY,
    TRANSPARENT,
};

pub(super) struct Layout {
    pub(super) width: i32,
    pub(super) height: i32,
    pub(super) radius: i32,
    phase: Phase,
    scale: Scale,
    mode: Option<ModeHeader>,
    dot: RECT,
    title: RECT,
    caller: Option<RECT>,
    caller_lines: Vec<String>,
    summary: Option<RECT>,
    step: Option<RECT>,
    hint: Option<RECT>,
    hint_tail: Option<RECT>,
    buttons: Option<[Action; 3]>,
}

#[derive(Clone, Copy)]
struct Scale(i32);

impl Scale {
    fn new(dpi: u32) -> Self {
        let dpi = if dpi == 0 { 96 } else { dpi.clamp(48, 768) };
        Self(dpi as i32)
    }

    fn px(self, units: i32) -> i32 {
        (units * self.0 + 48) / 96
    }
}

#[derive(Clone, Copy)]
struct Action {
    button: Button,
    bounds: RECT,
    radius: i32,
}

const BUTTON_HEIGHT: i32 = 32;
const BUTTON_LABEL_PADDING: i32 = 6;
const RETURN_TEXT: &str = "电脑已交还给你";
const TURBO_DETAIL: &str = "本次授权内，发送、上传、永久删除和提交不再询问。付款和提权仍需本人操作。";

struct ModeHeader {
    session_mode: SessionMode,
    badge: RECT,
    label: (RECT, Vec<String>),
    detail: Option<(RECT, Vec<String>)>,
}

impl ModeHeader {
    fn new(
        session_mode: SessionMode,
        explain: bool,
        scale: Scale,
        left: i32,
        right: i32,
        next_y: &mut i32,
    ) -> Self {
        let (label, preferred_width) = match session_mode {
            SessionMode::Normal => ("普通模式", 80),
            SessionMode::Turbo => ("Turbo 自由模式", 154),
        };
        let badge_width = scale.px(preferred_width).min(right - left);
        let padding = scale.px(8).min(badge_width / 8);
        let lines = measure_lines(label, scale, badge_width - 2 * padding, true);
        let line_height = scale.px(22);
        let badge = take_row(
            left,
            left + badge_width,
            next_y,
            line_height * lines.len() as i32,
        );
        let label = (
            rect(
                badge.left + padding,
                badge.top,
                badge.right - padding,
                badge.bottom,
            ),
            lines,
        );
        let detail = (session_mode == SessionMode::Turbo && explain).then(|| {
            let lines = measure_lines(TURBO_DETAIL, scale, right - left, false);
            let bounds = take_row(left, right, next_y, line_height * lines.len() as i32);
            (bounds, lines)
        });
        *next_y += scale.px(4);
        Self {
            session_mode,
            badge,
            label,
            detail,
        }
    }

    fn paint(&self, painter: &Painter, scale: Scale) -> Result<(), String> {
        let fill = match self.session_mode {
            SessionMode::Normal => rgb(246, 237, 242),
            SessionMode::Turbo => rgb(123, 58, 112),
        };
        painter.fill(self.badge, scale.px(10), fill)?;
        painter.lines(
            self.label.0,
            &self.label.1,
            scale.px(22),
            TextStyle::Mode(self.session_mode),
        )?;
        if let Some((bounds, lines)) = &self.detail {
            painter.lines(*bounds, lines, scale.px(22), TextStyle::Body)?;
        }
        Ok(())
    }
}

fn takeover_hint(view: &View, split: bool) -> (String, &'static str) {
    let action = if view.takeover.any_input {
        "晃动鼠标".to_owned()
    } else {
        format!("按 {}", view.takeover.label())
    };
    if split {
        (action, "随时接管")
    } else if view.takeover.any_input {
        (format!("{action}随时接管"), "")
    } else {
        (format!("{action} 随时接管"), "")
    }
}

impl Layout {
    pub(super) fn new(view: &View, dpi: u32, available_width: i32) -> Self {
        let scale = Scale::new(dpi);
        let expanded_active = view.phase == Phase::Active && view.expanded;
        let returned = matches!(view.phase, Phase::Released | Phase::Stopped);
        let caller_space = view.caller.chars().take(48).count() as i32 * 15;
        let preferred_width = match view.phase {
            Phase::Request => 650.max(caller_space + 54),
            Phase::Active if expanded_active => (caller_space + 112).clamp(480, 650),
            Phase::Active => (caller_space + 112).clamp(272, 380),
            Phase::Released | Phase::Stopped => 272,
            Phase::Settling => 300,
        };
        let width = available_width.clamp(0, scale.px(preferred_width));
        let side = scale.px(14).min(width / 8);
        let right = width - side;
        let dot_size = if right - side >= scale.px(72) {
            scale.px(14)
        } else {
            0
        };
        let left = side + dot_size + if dot_size > 0 { scale.px(8) } else { 0 };
        let top = scale.px(8);
        let title_height = scale.px(24);
        let line_height = scale.px(22);

        let button_sizes = [
            (
                Button::Start,
                scale.px(if view.takeover.any_input { 146 } else { 92 }),
            ),
            (Button::Decline, scale.px(54)),
            (Button::Toggle, scale.px(110)),
        ];
        let buttons_width =
            button_sizes.iter().map(|(_, width)| *width).sum::<i32>() + 2 * scale.px(8);
        let text_min = if view.takeover.any_input { 246 } else { 316 };
        let beside = view.phase == Phase::Request
            && right - left >= buttons_width + scale.px(text_min.max(caller_space + 164));
        let text_right = if beside {
            right - buttons_width - scale.px(12)
        } else {
            right
        };

        let mut next_y = top;
        let mode = view.visible_mode().map(|session_mode| {
            ModeHeader::new(
                session_mode,
                view.phase == Phase::Request || expanded_active,
                scale,
                side,
                right,
                &mut next_y,
            )
        });
        let body_top = next_y;
        let dot_top = body_top + (title_height - dot_size) / 2;
        let dot = rect(side, dot_top, side + dot_size, dot_top + dot_size);
        let header = take_row(left, text_right, &mut next_y, title_height);
        let status_width = scale.px(match view.phase {
            Phase::Request if view.countdown.is_some() => 146,
            Phase::Request => 104,
            Phase::Settling => 88,
            _ => 54,
        });
        let caller_gap = scale.px(6);
        let (title, caller) = if returned {
            (header, None)
        } else if rect_width(header) >= status_width + caller_gap + scale.px(50)
            && (view.phase != Phase::Request
                || rect_width(header) >= status_width + caller_gap + scale.px(caller_space))
        {
            let status_right = left + status_width;
            (
                RECT {
                    right: status_right,
                    ..header
                },
                Some(RECT {
                    left: status_right + caller_gap,
                    ..header
                }),
            )
        } else {
            (
                header,
                Some(take_row(left, text_right, &mut next_y, line_height)),
            )
        };

        let mut caller_lines = Vec::new();
        let caller = caller.map(|mut bounds| {
            let name = preview(&view.caller, "调用者未提供");
            caller_lines = measure_lines(&name, scale, rect_width(bounds), false);
            let added = caller_lines.len().saturating_sub(1) as i32 * line_height;
            bounds.bottom += added;
            next_y += added;
            bounds
        });
        let summary = (view.phase == Phase::Request || expanded_active)
            .then(|| take_row(left, text_right, &mut next_y, line_height));
        let step = expanded_active.then(|| take_row(left, text_right, &mut next_y, line_height));
        let separate_hint = view.phase == Phase::Request
            || expanded_active
            || (returned && rect_width(header) < scale.px(186));
        let (hint, hint_tail) = if separate_hint {
            let line = take_row(left, text_right, &mut next_y, line_height);
            let single_line = scale.px(if returned {
                106
            } else if view.takeover.any_input {
                120
            } else {
                304
            });
            let tail = (rect_width(line) < single_line)
                .then(|| take_row(left, text_right, &mut next_y, line_height));
            (Some(line), tail)
        } else {
            (None, None)
        };

        let buttons = if view.phase == Phase::Request && right - side >= scale.px(44) {
            let button_left = if beside { right - buttons_width } else { side };
            let button_top = if beside {
                (next_y + body_top - scale.px(BUTTON_HEIGHT)) / 2
            } else {
                next_y + scale.px(6)
            };
            let actions = place_buttons(
                scale,
                button_left,
                right,
                button_top,
                button_sizes,
                view.takeover.any_input,
            );
            next_y = actions
                .iter()
                .fold(next_y, |bottom, action| bottom.max(action.bounds.bottom));
            Some(actions)
        } else {
            None
        };
        let height = next_y + top;
        Self {
            width,
            height,
            radius: scale.px(18).min(width / 2).min(height / 2),
            phase: view.phase,
            scale,
            mode,
            dot,
            title,
            caller,
            caller_lines,
            summary,
            step,
            hint,
            hint_tail,
            buttons,
        }
    }

    pub(super) fn request_points(&self) -> Option<impl Iterator<Item = ((i32, i32), &'static str)>> {
        let center = |bounds: RECT| {
            (
                (bounds.left + bounds.right) / 2,
                (bounds.top + bounds.bottom) / 2,
            )
        };
        let [start, decline, toggle] = self.buttons?;
        let mode = self.mode.as_ref()?;
        Some(
            [
                (center(self.title), "title_covered"),
                (center(self.hint?), "hint_covered"),
                (center(start.bounds), "start_covered"),
                (center(decline.bounds), "decline_covered"),
                (center(toggle.bounds), "toggle_covered"),
                (center(self.caller?), "caller_covered"),
                (center(mode.badge), "mode_covered"),
            ]
            .into_iter()
            .chain(
                mode.detail
                    .as_ref()
                    .map(|(bounds, _)| (center(*bounds), "mode_detail_covered")),
            ),
        )
    }

    pub(super) fn hit(&self, client_x: i32, client_y: i32) -> Option<Button> {
        self.buttons
            .as_ref()?
            .iter()
            .find(|action| contains_rounded(action.bounds, action.radius, client_x, client_y))
            .map(|action| action.button)
    }

    pub(super) fn draw(&self, dc: HDC, view: &View) -> Result<(), String> {
        if self.phase != view.phase
            || self.mode.as_ref().map(|mode| mode.session_mode) != view.visible_mode()
            || (self.phase == Phase::Active && self.step.is_some() != view.expanded)
        {
            return Err("胶囊状态已变化，需要重新布局".into());
        }
        if self.width == 0 {
            return Ok(());
        }
        let panel = rect(0, 0, self.width, self.height);
        let _clip = if self.radius > 0 {
            let saved = SavedDc::new(dc)?;
            let outline = round_region(panel, self.radius)?;
            let result = unsafe { ExtSelectClipRgn(dc, Some(HRGN(outline.handle.0)), RGN_AND) };
            require(result != RGN_ERROR, "ExtSelectClipRgn")?;
            Some(saved)
        } else {
            None
        };
        let mut clip = RECT::default();
        let region_type = unsafe { GetClipBox(dc, &mut clip) };
        require(region_type != RGN_ERROR, "GetClipBox")?;
        if region_type == NULLREGION {
            return Ok(());
        }
        let Some(dirty) = intersection(panel, clip) else {
            return Ok(());
        };

        let memory = unsafe { CreateCompatibleDC(Some(dc)) };
        require(!memory.is_invalid(), "CreateCompatibleDC")?;
        let memory = MemoryDc(memory);
        let bitmap = unsafe { CreateCompatibleBitmap(dc, rect_width(dirty), rect_height(dirty)) };
        let bitmap = GdiObject::new(bitmap.into(), "CreateCompatibleBitmap")?;
        let _selected = Selected::new(memory.0, &bitmap)?;
        require(
            unsafe { SetViewportOrgEx(memory.0, -dirty.left, -dirty.top, None) }.as_bool(),
            "SetViewportOrgEx",
        )?;

        let painter = Painter::new(memory.0, dirty, self.scale)?;
        self.paint(&painter, panel, view)?;
        unsafe {
            BitBlt(
                dc,
                dirty.left,
                dirty.top,
                rect_width(dirty),
                rect_height(dirty),
                Some(memory.0),
                dirty.left,
                dirty.top,
                SRCCOPY,
            )
        }
        .map_err(|error| format!("绘制胶囊失败（BitBlt）：{error}"))
    }

    fn title_text(&self, any_input: bool) -> &'static str {
        match self.phase {
            Phase::Request => "请求开始操作",
            Phase::Settling if any_input => "请松开键鼠",
            Phase::Settling => "正在开始",
            Phase::Active => "操作中",
            Phase::Released if self.hint.is_some() => "已结束",
            Phase::Stopped if self.hint.is_some() => "已停手",
            Phase::Released => "已结束 · 电脑已交还给你",
            Phase::Stopped => "已停手 · 电脑已交还给你",
        }
    }

    fn paint(&self, painter: &Painter, panel: RECT, view: &View) -> Result<(), String> {
        let colors = palette(self.phase);
        let rim = self.scale.px(1);
        painter.fill(panel, 0, colors.edge)?;
        painter.fill(inset(panel, rim), (self.radius - rim).max(0), colors.face)?;
        if let Some(mode) = &self.mode {
            mode.paint(painter, self.scale)?;
        }
        painter.fill(self.dot, rect_width(self.dot) / 2, colors.halo)?;
        let center = inset(self.dot, (rect_width(self.dot) / 4).max(1));
        painter.fill(center, rect_width(center) / 2, colors.dot)?;
        if let (Phase::Request, Some(seconds)) = (self.phase, view.countdown) {
            painter.text(
                self.title,
                &format!("{seconds} 秒后自动开始"),
                TextStyle::Title,
            )?;
        } else {
            painter.text(
                self.title,
                self.title_text(view.takeover.any_input),
                TextStyle::Title,
            )?;
        }
        if let Some(bounds) = self.caller {
            painter.lines(
                bounds,
                &self.caller_lines,
                self.scale.px(22),
                TextStyle::Body,
            )?;
        }
        if let Some(bounds) = self.summary {
            let text = format!("摘要 · {}", preview(&view.summary, "未提供"));
            painter.text(bounds, &text, TextStyle::Body)?;
        }
        if let Some(bounds) = self.step {
            let text = format!("最新动作 · {}", preview(&view.step, "暂无动作信息"));
            painter.text(bounds, &text, TextStyle::Body)?;
        }
        if let Some(bounds) = self.hint {
            let split = self.hint_tail.is_some();
            let (head, tail, style) = match self.phase {
                Phase::Request | Phase::Active => {
                    let (head, tail) = takeover_hint(view, split);
                    (head, tail, TextStyle::Hint)
                }
                _ if split => ("电脑".to_owned(), "已交还给你", TextStyle::Body),
                _ => (RETURN_TEXT.to_owned(), "", TextStyle::Body),
            };
            painter.text(bounds, &head, style)?;
            if let Some(bounds) = self.hint_tail {
                painter.text(bounds, tail, style)?;
            }
        }
        if let Some(actions) = self.buttons {
            for action in actions {
                painter.button(action, self.scale, view)?;
            }
        }
        Ok(())
    }
}

fn place_buttons(
    scale: Scale,
    left: i32,
    right: i32,
    top: i32,
    sizes: [(Button, i32); 3],
    any_input: bool,
) -> [Action; 3] {
    let gap = scale.px(8);
    let mut cursor_left = left;
    let mut cursor_top = top;
    let mut row_bottom = top;
    sizes.map(|(button, ideal_width)| {
        let width = ideal_width.min(right - left);
        if cursor_left + width > right {
            cursor_left = left;
            cursor_top = row_bottom + gap;
        }
        let height = if any_input && button == Button::Start && width < scale.px(140) {
            scale.px(44)
        } else {
            scale.px(BUTTON_HEIGHT)
        };
        let bounds = rect(
            cursor_left,
            cursor_top,
            cursor_left + width,
            cursor_top + height,
        );
        cursor_left = bounds.right + gap;
        row_bottom = row_bottom.max(bounds.bottom);
        Action {
            button,
            bounds,
            radius: scale.px(11).min(width / 2).min(height / 2),
        }
    })
}

fn take_row(left: i32, right: i32, next_y: &mut i32, height: i32) -> RECT {
    let top = *next_y;
    *next_y += height;
    rect(left, top, right, *next_y)
}

fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
    RECT {
        left,
        top,
        right,
        bottom,
    }
}

fn rect_width(bounds: RECT) -> i32 {
    bounds.right - bounds.left
}

fn rect_height(bounds: RECT) -> i32 {
    bounds.bottom - bounds.top
}

fn inset(bounds: RECT, amount: i32) -> RECT {
    let horizontal = amount.min(rect_width(bounds) / 2);
    let vertical = amount.min(rect_height(bounds) / 2);
    rect(
        bounds.left + horizontal,
        bounds.top + vertical,
        bounds.right - horizontal,
        bounds.bottom - vertical,
    )
}

fn intersection(first: RECT, second: RECT) -> Option<RECT> {
    let overlap = rect(
        first.left.max(second.left),
        first.top.max(second.top),
        first.right.min(second.right),
        first.bottom.min(second.bottom),
    );
    (overlap.left < overlap.right && overlap.top < overlap.bottom).then_some(overlap)
}

fn contains_rounded(bounds: RECT, radius: i32, client_x: i32, client_y: i32) -> bool {
    if client_x < bounds.left
        || client_x >= bounds.right
        || client_y < bounds.top
        || client_y >= bounds.bottom
    {
        return false;
    }
    let pixel_x = client_x * 2 + 1;
    let pixel_y = client_y * 2 + 1;
    let nearest_x = pixel_x.clamp(2 * (bounds.left + radius), 2 * (bounds.right - radius));
    let nearest_y = pixel_y.clamp(2 * (bounds.top + radius), 2 * (bounds.bottom - radius));
    let delta_x = pixel_x - nearest_x;
    let delta_y = pixel_y - nearest_y;
    delta_x * delta_x + delta_y * delta_y <= 4 * radius * radius
}

fn wrap_caller(mut name: &str, fits: impl Fn(&str) -> bool) -> Vec<String> {
    let mut lines = Vec::new();
    while !name.is_empty() {
        if fits(name) {
            lines.push(name.to_owned());
            break;
        }
        let limit = name.char_indices()
            .map(|(offset, ch)| offset + ch.len_utf8())
            .take_while(|offset| fits(&name[..*offset]))
            .last()
            .unwrap_or_else(|| name.chars().next().map_or(0, char::len_utf8));
        let prefix = &name[..limit];
        if let Some(cut) = name.match_indices(" · ").map(|(at, _)| at)
            .take_while(|at| *at <= limit).last().filter(|at| *at > 0)
        {
            lines.push(name[..cut].to_owned());
            name = &name[cut + " · ".len()..];
        } else {
            let cut = prefix.rfind(' ').filter(|at| *at > 0).unwrap_or(limit);
            lines.push(name[..cut].to_owned());
            name = name[cut..].trim_start();
        }
    }
    lines
}

fn measure_lines(text: &str, scale: Scale, width: i32, bold: bool) -> Vec<String> {
    let dc = MemoryDc(unsafe { CreateCompatibleDC(None) });
    let (size, weight) = if bold {
        (15, FW_SEMIBOLD)
    } else {
        (14, FW_NORMAL)
    };
    let font = make_font(scale.px(size), weight.0 as i32).ok();
    let selected = font.as_ref().and_then(|font| Selected::new(dc.0, font).ok());
    wrap_caller(text, |candidate| {
        if selected.is_some() {
            let mut wide: Vec<u16> = candidate.encode_utf16().collect();
            let mut bounds = RECT::default();
            let flags = DT_SINGLELINE | DT_CALCRECT | DT_NOPREFIX;
            if unsafe { DrawTextW(dc.0, &mut wide, &mut bounds, flags) } > 0 {
                return rect_width(bounds) <= width;
            }
        }
        scale.px(candidate.chars().count() as i32 * 15) <= width
    })
}

fn preview(value: &str, fallback: &str) -> String {
    let mut glyphs = value.chars().map(|glyph| {
        if glyph.is_control()
            || glyph.is_whitespace()
            || matches!(glyph, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        {
            ' '
        } else {
            glyph
        }
    });
    let display: String = glyphs.by_ref().take(256).collect();
    let display = display.trim();
    if display.is_empty() {
        fallback.to_owned()
    } else if glyphs.next().is_some() {
        format!("{display}…")
    } else {
        display.to_owned()
    }
}

const fn rgb(red: u8, green: u8, blue: u8) -> COLORREF {
    COLORREF(red as u32 | (green as u32) << 8 | (blue as u32) << 16)
}

const FACE: COLORREF = rgb(255, 253, 254);
const PRIMARY: COLORREF = rgb(245, 188, 196);
const INK: COLORREF = rgb(42, 35, 44);
const SOFT_INK: COLORREF = rgb(93, 78, 89);
const ACCENT_INK: COLORREF = rgb(130, 55, 83);

struct Palette {
    face: COLORREF,
    edge: COLORREF,
    halo: COLORREF,
    dot: COLORREF,
}

fn palette(phase: Phase) -> Palette {
    match phase {
        Phase::Released => Palette {
            face: rgb(251, 255, 253),
            edge: rgb(188, 221, 207),
            halo: rgb(225, 245, 236),
            dot: rgb(62, 133, 102),
        },
        Phase::Stopped => Palette {
            face: rgb(255, 253, 248),
            edge: rgb(235, 208, 165),
            halo: rgb(255, 239, 211),
            dot: rgb(175, 102, 27),
        },
        _ => Palette {
            face: FACE,
            edge: if phase == Phase::Active {
                rgb(231, 167, 188)
            } else {
                rgb(238, 192, 207)
            },
            halo: rgb(252, 232, 239),
            dot: rgb(205, 99, 136),
        },
    }
}

#[derive(Clone, Copy)]
enum TextStyle {
    Title,
    Body,
    Hint,
    Mode(SessionMode),
    Primary,
    Secondary,
}

struct Painter {
    dc: HDC,
    dirty: RECT,
    title: GdiObject,
    body: GdiObject,
}

impl Painter {
    fn new(dc: HDC, dirty: RECT, scale: Scale) -> Result<Self, String> {
        require(unsafe { SetBkMode(dc, TRANSPARENT) } != 0, "SetBkMode")?;
        Ok(Self {
            dc,
            dirty,
            title: make_font(scale.px(15), FW_SEMIBOLD.0 as i32)?,
            body: make_font(scale.px(14), FW_NORMAL.0 as i32)?,
        })
    }

    fn fill(&self, bounds: RECT, radius: i32, color: COLORREF) -> Result<(), String> {
        if intersection(self.dirty, bounds).is_none() {
            return Ok(());
        }
        let brush = GdiObject::new(
            unsafe { CreateSolidBrush(color) }.into(),
            "CreateSolidBrush",
        )?;
        let handle = HBRUSH(brush.handle.0);
        if radius > 0 {
            let shape = round_region(bounds, radius)?;
            require(
                unsafe { FillRgn(self.dc, HRGN(shape.handle.0), handle) }.as_bool(),
                "FillRgn",
            )
        } else {
            require(
                unsafe { FillRect(self.dc, &bounds, handle) } != 0,
                "FillRect",
            )
        }
    }

    fn text(&self, mut bounds: RECT, text: &str, style: TextStyle) -> Result<(), String> {
        if text.is_empty() || rect_width(bounds) < 4 || intersection(self.dirty, bounds).is_none() {
            return Ok(());
        }
        let (font, color, align) = match style {
            TextStyle::Title => (&self.title, INK, DT_LEFT),
            TextStyle::Body => (&self.body, SOFT_INK, DT_LEFT),
            TextStyle::Hint => (&self.body, ACCENT_INK, DT_LEFT),
            TextStyle::Mode(SessionMode::Normal) => (&self.title, SOFT_INK, DT_CENTER),
            TextStyle::Mode(SessionMode::Turbo) => (&self.title, FACE, DT_CENTER),
            TextStyle::Primary => (&self.title, rgb(86, 36, 54), DT_CENTER),
            TextStyle::Secondary => (&self.body, INK, DT_CENTER),
        };
        let _selected = Selected::new(self.dc, font)?;
        require(
            unsafe { SetTextColor(self.dc, color) }.0 != CLR_INVALID,
            "SetTextColor",
        )?;
        let mut wide: Vec<u16> = text.encode_utf16().collect();
        let flags = align | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS;
        require(
            unsafe { DrawTextW(self.dc, &mut wide, &mut bounds, flags) } != 0,
            "DrawTextW",
        )
    }

    fn lines(
        &self,
        mut bounds: RECT,
        lines: &[String],
        line_height: i32,
        style: TextStyle,
    ) -> Result<(), String> {
        bounds.bottom -= line_height * lines.len().saturating_sub(1) as i32;
        for line in lines {
            self.text(bounds, line, style)?;
            bounds.top += line_height;
            bounds.bottom += line_height;
        }
        Ok(())
    }

    fn button(&self, action: Action, scale: Scale, view: &View) -> Result<(), String> {
        let expanded = view.expanded;
        let primary = action.button == Button::Start;
        let (outer, inner) = match action.button {
            Button::Start => (PRIMARY, PRIMARY),
            Button::Decline => (rgb(224, 209, 216), FACE),
            Button::Toggle => (rgb(230, 207, 219), rgb(252, 245, 249)),
        };
        self.fill(action.bounds, action.radius, outer)?;
        if !primary {
            let rim = scale.px(1);
            self.fill(
                inset(action.bounds, rim),
                (action.radius - rim).max(0),
                inner,
            )?;
        }
        let padding = scale
            .px(BUTTON_LABEL_PADDING)
            .min(rect_width(action.bounds) / 4);
        let text_area = RECT {
            left: action.bounds.left + padding,
            right: action.bounds.right - padding,
            ..action.bounds
        };
        if primary && rect_height(action.bounds) > scale.px(BUTTON_HEIGHT) {
            let middle = (text_area.top + text_area.bottom) / 2;
            let wording = if rect_width(text_area) >= scale.px(90) {
                "（松开键鼠）"
            } else {
                "松开键鼠"
            };
            self.text(
                RECT {
                    bottom: middle,
                    ..text_area
                },
                "开始",
                TextStyle::Primary,
            )?;
            return self.text(
                RECT {
                    top: middle,
                    ..text_area
                },
                wording,
                TextStyle::Primary,
            );
        }
        let narrow = rect_width(text_area) < scale.px(80);
        let text = match action.button {
            Button::Start if view.takeover.any_input => "开始（松开键鼠）",
            Button::Start => "开始",
            Button::Decline => "暂不",
            Button::Toggle if narrow && expanded => "收起",
            Button::Toggle if narrow => "展开",
            Button::Toggle if expanded => "运行时收起",
            Button::Toggle => "运行时展开",
        };
        let style = if primary {
            TextStyle::Primary
        } else {
            TextStyle::Secondary
        };
        self.text(text_area, text, style)
    }
}

fn make_font(size: i32, weight: i32) -> Result<GdiObject, String> {
    let font = unsafe {
        CreateFontW(
            -size,
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            u32::from(DEFAULT_PITCH.0),
            w!("Microsoft YaHei UI"),
        )
    };
    GdiObject::new(font.into(), "CreateFontW")
}

fn round_region(bounds: RECT, radius: i32) -> Result<GdiObject, String> {
    let diameter = 2 * radius
        .min(rect_width(bounds) / 2)
        .min(rect_height(bounds) / 2);
    let region = unsafe {
        CreateRoundRectRgn(
            bounds.left,
            bounds.top,
            bounds.right,
            bounds.bottom,
            diameter,
            diameter,
        )
    };
    GdiObject::new(region.into(), "CreateRoundRectRgn")
}

fn require(succeeded: bool, operation: &str) -> Result<(), String> {
    if succeeded {
        Ok(())
    } else {
        Err(format!("绘制胶囊失败（{operation}）"))
    }
}

struct MemoryDc(HDC);

impl Drop for MemoryDc {
    fn drop(&mut self) {
        let _ = unsafe { DeleteDC(self.0) };
    }
}

struct GdiObject {
    handle: HGDIOBJ,
}

impl GdiObject {
    fn new(handle: HGDIOBJ, operation: &str) -> Result<Self, String> {
        require(!handle.is_invalid(), operation)?;
        Ok(Self { handle })
    }
}

impl Drop for GdiObject {
    fn drop(&mut self) {
        let _ = unsafe { DeleteObject(self.handle) };
    }
}

struct Selected<'object> {
    dc: HDC,
    previous: HGDIOBJ,
    _object: &'object GdiObject,
}

impl<'object> Selected<'object> {
    fn new(dc: HDC, object: &'object GdiObject) -> Result<Self, String> {
        let previous = unsafe { SelectObject(dc, object.handle) };
        require(!previous.is_invalid(), "SelectObject")?;
        Ok(Self {
            dc,
            previous,
            _object: object,
        })
    }
}

impl Drop for Selected<'_> {
    fn drop(&mut self) {
        let _ = unsafe { SelectObject(self.dc, self.previous) };
    }
}

struct SavedDc {
    dc: HDC,
    saved: i32,
}

impl SavedDc {
    fn new(dc: HDC) -> Result<Self, String> {
        let saved = unsafe { SaveDC(dc) };
        require(saved != 0, "SaveDC")?;
        Ok(Self { dc, saved })
    }
}

impl Drop for SavedDc {
    fn drop(&mut self) {
        let _ = unsafe { RestoreDC(self.dc, self.saved) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(phase: Phase, expanded: bool) -> View {
        View {
            takeover: crate::Takeover::default(),
            countdown: Some(super::super::COUNTDOWN_SECONDS),
            phase,
            session_mode: SessionMode::Normal,
            expanded,
            caller: "调用者 & 审核任务".into(),
            summary: "查看当前说明".into(),
            step: "正在读取第二段内容".into(),
        }
    }

    #[test]
    fn request_and_active_show_the_effective_takeover_instruction() {
        for phase in [Phase::Request, Phase::Active] {
            let mut current = view(phase, true);
            for (mode, key, expected) in [
                ("hotkey", "", "按 Ctrl+Alt+Shift+Esc 随时接管"),
                (
                    "hotkey",
                    " win + control + f10 ",
                    "按 Ctrl+Win+F10 随时接管",
                ),
                ("any_input", "Ctrl+Alt+P", "晃动鼠标随时接管"),
            ] {
                current.takeover = crate::Takeover::parse(mode, key).unwrap();
                for dpi in [96, 120, 144, 192] {
                    let layout = Layout::new(&current, dpi, 1600);
                    assert!(layout.hint.is_some() && layout.hint_tail.is_none());
                    assert_eq!(takeover_hint(&current, false).0, expected);
                    for button in layout.buttons.into_iter().flatten() {
                        assert!(intersection(layout.hint.unwrap(), button.bounds).is_none());
                    }
                }
            }
        }
    }

    #[test]
    fn compact_signature_wraps_without_losing_conversation_or_purpose() {
        let mut current = view(Phase::Active, false);
        current.caller = "Desktop Assistant · 周报整理对话 · 核对本周新增条目".into();
        let compact = Layout::new(&current, 144, 1920);
        assert_eq!(compact.caller_lines, ["Desktop Assistant · 周报整理对话", "核对本周新增条目"]);
        assert!(compact.height > 60);
        assert_eq!(wrap_caller("甲乙丙丁戊", |part| part.chars().count() <= 2), ["甲乙", "丙丁", "戊"]);
        assert_eq!(wrap_caller("甲乙", |_| false), ["甲", "乙"]);
        current.caller = "示例助手".into();
        let short = Layout::new(&current, 144, 1920);
        assert_eq!(short.caller_lines, ["示例助手"]);
        assert!(short.height < compact.height);
    }

    #[test]
    fn long_caller_keeps_the_identifying_end_and_clear_button_area() {
        let mut current = view(Phase::Request, true);
        current.caller = "甲".repeat(48);
        for dpi in [96, 120, 144, 192] {
            let layout = Layout::new(&current, dpi, 1800);
            let bounds = layout.caller.unwrap();
            assert!(rect_width(bounds) >= layout.scale.px(48 * 14));
            for button in layout.buttons.unwrap() {
                assert!(intersection(bounds, button.bounds).is_none());
            }
        }
    }

    #[test]
    fn visibility_probes_match_buttons_and_mode_text_areas() {
        for (dpi, width) in [(96, 2560), (144, 2560), (192, 800), (144, 480)] {
            let mut request = view(Phase::Request, true);
            for session_mode in [SessionMode::Normal, SessionMode::Turbo] {
                request.session_mode = session_mode;
                let layout = Layout::new(&request, dpi, width);
                let mut expected = vec![
                    None,
                    None,
                    Some(Button::Start),
                    Some(Button::Decline),
                    Some(Button::Toggle),
                    None,
                    None,
                ];
                if session_mode == SessionMode::Turbo {
                    expected.push(None);
                }
                assert!(layout
                    .request_points()
                    .unwrap()
                    .map(|((left, top), _)| layout.hit(left, top))
                    .eq(expected));
            }
            assert!(Layout::new(&view(Phase::Active, true), dpi, width)
                .request_points()
                .is_none());
        }
    }

    #[test]
    fn mode_header_stays_above_caller_hotkey_and_controls_without_clipping() {
        for (dpi, width) in [(96, 240), (144, 480), (192, 800), (144, 1920)] {
            for (phase, expanded) in [
                (Phase::Request, false),
                (Phase::Settling, true),
                (Phase::Active, true),
                (Phase::Active, false),
                (Phase::Released, false),
                (Phase::Stopped, false),
            ] {
                for session_mode in [SessionMode::Normal, SessionMode::Turbo] {
                    let mut current = view(phase, expanded);
                    current.caller = format!("Desktop Assistant · {}尾", "甲".repeat(27));
                    current.session_mode = session_mode;
                    let layout = Layout::new(&current, dpi, width);
                    let Some(header) = layout.mode.as_ref() else {
                        assert!(matches!(phase, Phase::Released | Phase::Stopped));
                        continue;
                    };
                    assert_eq!(header.session_mode, session_mode);
                    assert_eq!(
                        header.label.1.concat().replace(' ', ""),
                        match session_mode {
                            SessionMode::Normal => "普通模式",
                            SessionMode::Turbo => "Turbo自由模式",
                        }
                    );
                    assert!(layout.caller_lines.last().unwrap().ends_with('尾'));
                    let explain = session_mode == SessionMode::Turbo
                        && (phase == Phase::Request || (phase == Phase::Active && expanded));
                    assert_eq!(header.detail.is_some(), explain);
                    let bottom = if let Some((bounds, lines)) = &header.detail {
                        assert_eq!(lines.concat(), TURBO_DETAIL);
                        assert!(bounds.top >= header.badge.bottom);
                        assert!(bounds.right <= layout.width);
                        if width == 240 {
                            assert!(lines.len() > 1);
                        }
                        bounds.bottom
                    } else {
                        header.badge.bottom
                    };
                    assert!(layout.title.top >= bottom);
                    assert!(layout.caller.unwrap().top >= bottom);
                    assert!(layout.hint.is_none_or(|hint| hint.top >= bottom));
                    assert!(layout
                        .buttons
                        .into_iter()
                        .flatten()
                        .all(|button| button.bounds.top >= bottom));
                }
            }
        }
    }

    #[test]
    fn request_buttons_hit_only_their_visible_shapes() {
        for expanded in [false, true] {
            for (dpi, width) in [(96, 800), (96, 192), (144, 320), (192, 320), (96, 76)] {
                let layout = Layout::new(&view(Phase::Request, expanded), dpi, width);
                let [start, decline, toggle] = layout.buttons.unwrap();
                assert!(layout.summary.is_some());
                for action in [start, decline, toggle] {
                    let bounds = action.bounds;
                    assert_eq!(
                        layout.hit(
                            (bounds.left + bounds.right) / 2,
                            (bounds.top + bounds.bottom) / 2
                        ),
                        Some(action.button),
                    );
                    assert_eq!(layout.hit(bounds.left, bounds.top), None);
                    assert_eq!(
                        layout.hit(bounds.right, (bounds.top + bounds.bottom) / 2),
                        None
                    );
                    assert!(intersection(layout.summary.unwrap(), bounds).is_none());
                }
                assert_eq!(layout.hit(-1, 0), None);
                assert_eq!(layout.hit(layout.width, layout.height), None);
            }
        }
    }

    #[test]
    fn no_controls_outside_the_request_phase() {
        let request = Layout::new(&view(Phase::Request, true), 96, 320);
        let old_buttons = request.buttons.unwrap();
        for phase in [
            Phase::Settling,
            Phase::Active,
            Phase::Released,
            Phase::Stopped,
        ] {
            for expanded in [false, true] {
                let layout = Layout::new(&view(phase, expanded), 96, 320);
                assert!(layout.buttons.is_none());
                for button in old_buttons {
                    let bounds = button.bounds;
                    assert_eq!(
                        layout.hit(
                            (bounds.left + bounds.right) / 2,
                            (bounds.top + bounds.bottom) / 2
                        ),
                        None
                    );
                }
            }
        }
    }

    #[test]
    fn active_preference_changes_information_density_not_clickability() {
        let expanded = Layout::new(&view(Phase::Active, true), 96, 900);
        let compact = Layout::new(&view(Phase::Active, false), 96, 900);
        assert!(compact.width < expanded.width && compact.height < expanded.height);
        assert!(compact.caller.is_some());
        assert!(compact.summary.is_none() && compact.step.is_none() && compact.hint.is_none());
        assert!(expanded.summary.is_some() && expanded.step.is_some() && expanded.hint.is_some());
        let mut update = view(Phase::Active, true);
        update.step = "很长的操作描述".repeat(100);
        let updated = Layout::new(&update, 96, 900);
        assert_eq!(
            (updated.width, updated.height),
            (expanded.width, expanded.height)
        );
    }

    #[test]
    fn local_geometry_fits_the_available_width_and_scales_with_dpi() {
        for phase in [
            Phase::Request,
            Phase::Settling,
            Phase::Active,
            Phase::Released,
            Phase::Stopped,
        ] {
            for dpi in [0, 96, 120, 144, 192, 384, u32::MAX] {
                for available in [0, 1, 76, 156, 210, 320, 520, 1024, 2048] {
                    let layout = Layout::new(&view(phase, true), dpi, available);
                    assert!(layout.width <= available);
                    assert!(
                        layout.radius >= 0 && 2 * layout.radius <= layout.width.min(layout.height)
                    );
                    let rows = [
                        Some(layout.title),
                        Some(layout.dot),
                        layout.mode.as_ref().map(|mode| mode.badge),
                        layout.mode.as_ref().map(|mode| mode.label.0),
                        layout
                            .mode
                            .as_ref()
                            .and_then(|mode| mode.detail.as_ref().map(|detail| detail.0)),
                        layout.caller,
                        layout.summary,
                        layout.step,
                        layout.hint,
                        layout.hint_tail,
                    ];
                    let mut bounds: Vec<_> = rows.into_iter().flatten().collect();
                    if let Some(actions) = layout.buttons {
                        assert!(intersection(actions[0].bounds, actions[1].bounds).is_none());
                        assert!(intersection(actions[0].bounds, actions[2].bounds).is_none());
                        assert!(intersection(actions[1].bounds, actions[2].bounds).is_none());
                        bounds.extend(actions.map(|action| action.bounds));
                    }
                    for bounds in bounds {
                        assert!(
                            0 <= bounds.left
                                && bounds.left <= bounds.right
                                && bounds.right <= layout.width
                        );
                        assert!(
                            0 <= bounds.top
                                && bounds.top <= bounds.bottom
                                && bounds.bottom <= layout.height
                        );
                    }
                }
            }
        }
        let standard = Layout::new(&view(Phase::Active, false), 96, 1000);
        let scaled = Layout::new(&view(Phase::Active, false), 192, 1000);
        assert_eq!(
            (scaled.width, scaled.height, scaled.radius),
            (standard.width * 2, standard.height * 2, standard.radius * 2)
        );
    }

    #[test]
    fn narrow_handback_moves_the_explanation_below_the_status() {
        for phase in [Phase::Released, Phase::Stopped] {
            let wide = Layout::new(&view(phase, true), 96, 300);
            let narrow = Layout::new(&view(phase, true), 144, 190);
            assert!(wide.hint.is_none());
            assert!(narrow.hint.unwrap().top >= narrow.title.bottom);
            assert!(narrow.hint_tail.unwrap().top >= narrow.hint.unwrap().bottom);
        }
    }
}
