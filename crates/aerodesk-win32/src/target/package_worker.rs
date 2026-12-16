use super::shell::{ComMtaGuard, InvokeGate};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

static IN_USE: AtomicBool = AtomicBool::new(false);

struct Slot;

impl Drop for Slot {
    fn drop(&mut self) {
        IN_USE.store(false, Ordering::Release);
    }
}

enum Reply<Value> {
    BeforeActivation,
    Done(Result<Value, String>),
}

pub(super) struct Failure {
    pub committed: bool,
    pub message: String,
}

pub(super) fn run<Value: Send + 'static>(
    timeout: Duration,
    allowed: &impl Fn() -> bool,
    task: impl FnOnce(&dyn Fn() -> bool, &dyn Fn() -> bool) -> Result<Value, String> + Send + 'static,
) -> Result<Value, Failure> {
    let gate = InvokeGate::new();
    let fail = |message: String| Failure {
        committed: !gate.cancel(),
        message,
    };
    if !allowed() || IN_USE.swap(true, Ordering::AcqRel) {
        return Err(fail("控制已撤销或上一次商店应用查询尚未退出".into()));
    }
    let slot = Slot;
    let deadline = Instant::now() + timeout;
    let worker_gate = gate.clone();
    let (events, replies) = mpsc::channel();
    let (permit, approval) = mpsc::channel::<()>();
    std::thread::Builder::new()
        .name("aerodesk-packages".into())
        .spawn(move || {
            let result = (|| {
                let _com = ComMtaGuard::enter()?;
                let live = || !worker_gate.is_cancelled() && Instant::now() < deadline;
                let commit = || {
                    live()
                        && events.send(Reply::BeforeActivation).is_ok()
                        && approval.recv().is_ok()
                        && live()
                        && worker_gate.try_commit()
                };
                task(&live, &commit)
            })();
            drop(slot);
            let _ = events.send(Reply::Done(result));
        })
        .map_err(|_| fail("未能建立商店应用查询线程".into()))?;
    loop {
        if !allowed() {
            return Err(fail("已停止等待商店应用".into()));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(fail("等待系统应用服务超时".into()));
        }
        match replies.recv_timeout(remaining.min(Duration::from_millis(15))) {
            Ok(Reply::BeforeActivation) => {
                if !allowed() || Instant::now() >= deadline || permit.send(()).is_err() {
                    return Err(fail("未获准激活商店应用".into()));
                }
            }
            Ok(Reply::Done(result)) => return result.map_err(fail),
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => {
                return Err(fail("系统应用服务提前退出".into()));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handoff_before_commit_prevents_dispatch_and_after_commit_is_unknown() {
        let timeout = Duration::from_secs(2);
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        let signal = cancel.clone();
        let uncommitted = run(
            timeout,
            &|| !cancel.load(Ordering::Acquire),
            move |_, commit| {
                signal.store(true, Ordering::Release);
                assert!(!commit());
                Ok(())
            },
        )
        .unwrap_err();
        assert!(!uncommitted.committed);
        let deadline = Instant::now() + timeout;
        while IN_USE.load(Ordering::Acquire) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        let committed = run(timeout, &|| true, |_, commit| {
            assert!(commit());
            Err::<(), _>("模拟提交后失联".into())
        })
        .unwrap_err();
        assert!(committed.committed);
    }
}
