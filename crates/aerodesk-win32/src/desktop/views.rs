use super::*;
use crate::{capture::FRAME_LIFETIME, target};
use aerodesk_protocol::{ActionEffect, ActionPhase};

impl Snapshot {
    pub(super) fn has_image(&self, id: &str, epoch: u64) -> bool {
        self.id == id
            && self.epoch == epoch
            && self
                .image_at
                .is_some_and(|stamp| stamp.elapsed() < FRAME_LIFETIME)
    }
}

impl<Reader: Accessibility> WindowsDesktop<Reader> {
    pub(super) fn copy_snapshot(
        &self,
        epoch: u64,
        snapshot: &str,
        region: Option<[i32; 4]>,
        active: impl Fn() -> bool,
    ) -> Result<(), String> {
        if !active() {
            return Err("stale_ref:复制前窗口或控制已改变".into());
        }
        let image = self.pictures.clipboard_image(epoch, snapshot, region)?;
        crate::clipboard::put_image(image, active)
    }

    pub(super) fn windows(&self, request: &WindowsRequest, epoch: u64) -> WindowsResult {
        let fail = |code, reason: String| WindowsResult {
            ok: false,
            skill_hints: Vec::new(),
            windows: Vec::new(),
            tray_items: Vec::new(),
            tray_total: 0,
            tray_omitted: 0,
            windows_omitted: 0,
            control_epoch: Some(epoch),
            code: Some(code),
            message: Some(reason),
            next: Some(if code == ErrorCode::UserControl {
                NextHint::ObserveAfterResume
            } else {
                NextHint::Reobserve
            }),
            owner: None,
        };
        let (cancel, handoff) = match self.activate(epoch) {
            Ok(signals) => signals,
            Err(reason) if reason.starts_with("user_control:") => {
                return fail(ErrorCode::UserControl, reason)
            }
            Err(reason) if reason.starts_with("busy:") => return fail(ErrorCode::Busy, reason),
            Err(reason) => return fail(ErrorCode::InternalError, reason),
        };
        let allowed = || self.current(epoch) && !cancel.load(Ordering::Acquire);
        let result = target::list_windows(request, epoch, allowed);
        if let Some(reason) = handoff.diagnostic("查询窗口") {
            let code = if handoff.detected() {
                ErrorCode::UserControl
            } else {
                ErrorCode::InternalError
            };
            fail(code, reason)
        } else if !allowed() {
            fail(ErrorCode::StaleRef, "查询期间控制已改变".into())
        } else {
            result
        }
    }

    pub(super) fn zoom_original(&self, request: &ZoomRequest, epoch: u64) -> ZoomResult {
        let fail = |code, reason: &str| ZoomResult {
            ok: false,
            copied_to_clipboard: false,
            snapshot_id: None,
            control_epoch: Some(epoch),
            image: None,
            ocr_text: None,
            code: Some(code),
            message: Some(reason.to_owned()),
            next: Some(if code == ErrorCode::InvalidParams {
                NextHint::FixRequest
            } else {
                NextHint::Reobserve
            }),
            owner: None,
        };
        if request.ocr {
            return fail(ErrorCode::InvalidParams, "当前没有文字识别能力");
        }
        let Ok(work) = self.work.try_lock() else {
            return fail(ErrorCode::Busy, "另一项桌面操作正在执行");
        };
        let valid = || {
            self.current(epoch)
                && work.snapshot.as_ref().is_some_and(|known| {
                    known.epoch == epoch && known.target.current(false)
                })
        };
        if !valid() {
            return fail(ErrorCode::StaleRef, "这张原图不可用，请重新观察");
        }
        let id = format!(
            "{}:z{}",
            request.snapshot_id,
            self.snapshots.fetch_add(1, Ordering::Relaxed)
        );
        let result = self
            .pictures
            .get(epoch, &request.snapshot_id, request.region, Some(id), None);
        if !valid() {
            return fail(ErrorCode::StaleRef, "裁切时窗口或控制已经改变");
        }
        if request.copy_to_clipboard && result.is_ok() {
            let active = || {
                valid()
                    && self.overlay.connected(epoch)
                    && self.active.lock().is_ok_and(|guard| {
                        guard.as_ref().is_some_and(|session| {
                            session.epoch == epoch && !session.cancel.load(Ordering::Acquire)
                        })
                    })
            };
            if let Err(reason) =
                self.copy_snapshot(epoch, &request.snapshot_id, Some(request.region), active)
            {
                let code = if reason.starts_with("stale_ref:") {
                    ErrorCode::StaleRef
                } else {
                    ErrorCode::InternalError
                };
                return fail(code, &reason);
            }
        }
        match result {
            Ok(image) => ZoomResult {
                ok: true,
                copied_to_clipboard: request.copy_to_clipboard,
                snapshot_id: Some(request.snapshot_id.clone()),
                control_epoch: Some(epoch),
                image: Some(image),
                ocr_text: None,
                code: None,
                message: None,
                next: None,
                owner: None,
            },
            Err(reason) if reason.starts_with("invalid_params:") => {
                fail(ErrorCode::InvalidParams, &reason)
            }
            Err(reason) if reason.starts_with("stale_ref:") => fail(ErrorCode::StaleRef, &reason),
            Err(reason) => fail(ErrorCode::InternalError, &reason),
        }
    }

    pub(super) fn launch_verified(
        &self,
        request: &LaunchAppRequest,
        epoch: u64,
        disconnect: &DisconnectSignal,
    ) -> LaunchAppResult {
        let failed = |code, reason: &str| LaunchAppResult {
            ok: false,
            post_observe: None,
            skill_hints: Vec::new(),
            phase: ActionPhase::Failed,
            effect: ActionEffect::None,
            window: None,
            reused: false,
            control_epoch: Some(epoch),
            code: Some(code),
            message: Some(reason.into()),
            next: Some(if code == ErrorCode::UserControl {
                NextHint::ObserveAfterResume
            } else {
                NextHint::Reobserve
            }),
            owner: None,
        };
        if disconnect.is_triggered() || !self.current(epoch) {
            return failed(ErrorCode::StaleRef, "请求已中断，未启动应用");
        }
        let (cancel, handoff) = match self.activate(epoch) {
            Ok(signals) => signals,
            Err(reason) if reason.starts_with("user_control:") => {
                return failed(ErrorCode::UserControl, &reason)
            }
            Err(reason) if reason.starts_with("busy:") => return failed(ErrorCode::Busy, &reason),
            Err(reason) => return failed(ErrorCode::InternalError, &reason),
        };
        let Ok(mut work) = self.work.try_lock() else {
            return failed(ErrorCode::Busy, "另一项操作正在执行");
        };
        let allowed =
            || self.current(epoch) && !cancel.load(Ordering::Acquire) && !disconnect.is_triggered();
        work.snapshot = None;
        work.last_picture_window = None;
        self.pictures.forget_window();
        let mut result = target::launch(request, epoch, allowed);
        if !allowed() {
            result.ok = false;
            result.window = None;
            let submitted =
                result.effect != ActionEffect::None || result.phase == ActionPhase::Submitted;
            result.phase = if submitted {
                ActionPhase::Unknown
            } else {
                ActionPhase::Cancelled
            };
            if submitted {
                result.effect = ActionEffect::Unverified;
            }
            if handoff.detected() {
                result.code = Some(ErrorCode::UserControl);
                result.next = Some(NextHint::ObserveAfterResume);
            } else {
                result.code = Some(if submitted {
                    ErrorCode::OutcomeUnknown
                } else {
                    ErrorCode::StaleRef
                });
                result.next = Some(NextHint::InspectTarget);
            }
            result.message = Some("已停止等待窗口，不重新启动或切换焦点".into());
        }
        result
    }
}
