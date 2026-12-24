use crate::native::{unknown, NativeUia, WriteStage};
use aerodesk_protocol::{
    BeforeCondition, ElementRef, Evidence, ExpectCondition, UiElementSummary, WindowSummary,
    MAX_JSONL_LINE_BYTES,
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::mem::size_of;
use std::os::windows::io::{AsHandle, AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    mpsc::{self, SyncSender},
    Arc, Mutex, MutexGuard, PoisonError,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::JobObjects::*;
use windows::Win32::System::Threading::{TerminateProcess, WaitForSingleObject, CREATE_NO_WINDOW};
use windows::Win32::UI::HiDpi::*;

pub type Inspection = (WindowSummary, Vec<UiElementSummary>, bool);

const STALE_REF: &str = "stale_ref:请重新观察窗口";
const INTERRUPTED: &str = "控件进程已中断";
const TIMED_OUT: &str = "控件进程未在本次时限内应答";
static NEXT_PROCESS_REF: AtomicU64 = AtomicU64::new(1);
static NEXT_CONTROL_REQUEST: AtomicU64 = AtomicU64::new(1);

#[derive(Serialize, Deserialize)]
enum Query {
    Ping,
    Inspect {
        snapshot: String,
        limit: usize,
    },
    Read {
        target: ElementRef,
        require_focus: bool,
    },
    #[serde(rename = "ControlV2")]
    Control {
        request_id: u64,
        target: ElementRef,
        action: String,
        value: Option<String>,
        before: Option<BeforeCondition>,
        expect: Option<ExpectCondition>,
    },
    Probe {
        point: Option<[i32; 2]>,
    },
}

impl Query {
    fn write_request(&self) -> Option<u64> {
        match self {
            Self::Control {
                request_id, action, ..
            } if matches!(action.as_str(), "invoke" | "select" | "set_value") => Some(*request_id),
            _ => None,
        }
    }
}

#[derive(Serialize, Deserialize)]
enum Reply {
    Ready,
    Snapshot(Inspection),
    Text(String),
    WriteReady { request_id: u64, stage: WriteStage },
    Controlled(Evidence),
    Probed(UiElementSummary),
    Rejected(String),
}

#[derive(Serialize, Deserialize)]
struct WriteDecision {
    request_id: u64,
    stage: WriteStage,
    remaining: Option<Duration>,
}

impl WriteDecision {
    fn accepted_until(
        self,
        request_id: u64,
        stage: WriteStage,
        ready_at: Instant,
        now: Instant,
    ) -> io::Result<Option<Instant>> {
        if self.request_id != request_id || self.stage != stage {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(self
            .remaining
            .and_then(|remaining| ready_at.checked_add(remaining))
            .filter(|deadline| now < *deadline))
    }
}

fn receive<T: DeserializeOwned>(source: &mut impl BufRead) -> io::Result<Option<T>> {
    let mut data = Vec::new();
    let count = source
        .take(MAX_JSONL_LINE_BYTES as u64 + 1)
        .read_until(b'\n', &mut data)?;
    if count == 0 {
        return Ok(None);
    }
    if count > MAX_JSONL_LINE_BYTES || data.last() != Some(&b'\n') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "控件消息超长或不完整",
        ));
    }
    serde_json::from_slice(&data)
        .map(Some)
        .map_err(|_| io::ErrorKind::InvalidData.into())
}

fn send(target: &mut impl Write, value: &impl Serialize) -> io::Result<()> {
    let mut data = serde_json::to_vec(value)?;
    if data.len() >= MAX_JSONL_LINE_BYTES {
        return Err(io::ErrorKind::InvalidData.into());
    }
    data.push(b'\n');
    target.write_all(&data)?;
    target.flush()
}

fn request_write(
    input: &mut impl BufRead,
    output: &mut impl Write,
    request_id: u64,
    stage: WriteStage,
) -> io::Result<Option<Instant>> {
    let ready_at = Instant::now();
    send(output, &Reply::WriteReady { request_id, stage })?;
    receive::<WriteDecision>(input)?
        .ok_or(io::ErrorKind::UnexpectedEof)?
        .accepted_until(request_id, stage, ready_at, Instant::now())
}

fn receive_reply(output: &mut impl BufRead) -> io::Result<Reply> {
    receive(output)?.ok_or_else(|| io::ErrorKind::UnexpectedEof.into())
}

fn exchange_ipc(
    input: &mut impl Write,
    output: &mut impl BufRead,
    query: &Query,
    mut approve: impl FnMut(WriteStage) -> Option<Instant>,
) -> io::Result<Reply> {
    let write_request = query.write_request();
    let can_focus = matches!(query, Query::Control { action, .. } if action == "set_value");
    send(input, query)?;
    let mut decision = None;
    loop {
        match receive_reply(output)? {
            Reply::WriteReady { request_id, stage } => {
                let in_order = match (decision, stage) {
                    (None, WriteStage::Focus) => can_focus,
                    (None | Some((WriteStage::Focus, true)), WriteStage::Execute) => true,
                    _ => false,
                };
                if write_request != Some(request_id) || !in_order {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                let remaining = approve(stage)
                    .and_then(|deadline| deadline.checked_duration_since(Instant::now()))
                    .filter(|remaining| !remaining.is_zero());
                send(
                    input,
                    &WriteDecision {
                        request_id,
                        stage,
                        remaining,
                    },
                )?;
                decision = Some((stage, remaining.is_some()));
            }
            Reply::Controlled(_)
                if write_request.is_some() && decision != Some((WriteStage::Execute, true)) =>
            {
                return Err(io::ErrorKind::InvalidData.into());
            }
            reply => {
                return match (query, &reply) {
                    (_, Reply::Rejected(_))
                    | (Query::Ping, Reply::Ready)
                    | (Query::Inspect { .. }, Reply::Snapshot(_))
                    | (Query::Read { .. }, Reply::Text(_))
                    | (Query::Control { .. }, Reply::Controlled(_))
                    | (Query::Probe { .. }, Reply::Probed(_)) => Ok(reply),
                    _ => Err(io::ErrorKind::InvalidData.into()),
                };
            }
        }
    }
}

fn native_uia(slot: &mut Option<NativeUia>) -> Result<&mut NativeUia, String> {
    if slot.is_none() {
        let mode = DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2;
        unsafe {
            if !AreDpiAwarenessContextsEqual(GetThreadDpiAwarenessContext(), mode).as_bool() {
                SetProcessDpiAwarenessContext(mode).map_err(|error| error.to_string())?;
            }
        }
        *slot = Some(NativeUia::new()?);
    }
    slot.as_mut().ok_or_else(|| "控件服务不可用".into())
}

pub fn run_worker() -> Result<(), String> {
    serve_worker(&mut io::stdin().lock(), &mut io::stdout().lock())
}

fn serve_worker(input: &mut impl BufRead, output: &mut impl Write) -> Result<(), String> {
    let mut uia: Option<NativeUia> = None;
    let mut last_control = 0;
    while let Some(query) = receive::<Query>(input).map_err(|err| err.to_string())? {
        let mut write_io_error = None;
        let reply = match query {
            Query::Ping => Ok(Reply::Ready),
            Query::Inspect { snapshot, limit } => native_uia(&mut uia)?
                .inspect(&snapshot, limit.clamp(1, 256))
                .map(Reply::Snapshot),
            Query::Read {
                target,
                require_focus,
            } => match uia.as_mut() {
                Some(native) => native.read(&target, require_focus).map(Reply::Text),
                None => Err(STALE_REF.into()),
            },
            Query::Control {
                request_id,
                target,
                action,
                value,
                before,
                expect,
            } => {
                if request_id <= last_control {
                    return Err("控件请求重复或乱序".into());
                }
                last_control = request_id;
                match uia.as_ref() {
                    Some(native) => native
                        .control(
                            &target,
                            &action,
                            value.as_deref(),
                            before.as_ref(),
                            expect.as_ref(),
                            |stage| match request_write(input, output, request_id, stage) {
                                Ok(Some(deadline)) => Ok(deadline),
                                Ok(None) => Err("busy:控件写入未获许可或许可已超时".into()),
                                Err(error) => {
                                    write_io_error = Some(error);
                                    Err("控件写入许可通信中断".into())
                                }
                            },
                        )
                        .map(Reply::Controlled),
                    None => Err(STALE_REF.into()),
                }
            }
            Query::Probe { point } => native_uia(&mut uia)?.probe(point).map(Reply::Probed),
        };
        if let Some(error) = write_io_error {
            return Err(error.to_string());
        }
        send(output, &reply.unwrap_or_else(Reply::Rejected)).map_err(|err| err.to_string())?;
    }
    Ok(())
}

fn job() -> windows::core::Result<OwnedHandle> {
    let handle = unsafe { CreateJobObjectW(None, PCWSTR::null())? };
    let owned = unsafe { OwnedHandle::from_raw_handle(handle.0) };
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    unsafe {
        SetInformationJobObject(
            handle,
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )?;
    }
    Ok(owned)
}

enum ExchangeEvent {
    WriteReady(WriteStage, SyncSender<Option<Instant>>),
    Finished(Reply),
}

type Exchange = (Query, SyncSender<io::Result<ExchangeEvent>>);

#[derive(Default)]
struct Permits {
    offered: Option<WriteStage>,
}

impl Permits {
    fn forward(
        &mut self,
        stage: WriteStage,
        deadline: Option<Instant>,
        decision: &SyncSender<Option<Instant>>,
    ) -> Result<(), String> {
        decision.try_send(deadline).map_err(|_| "控件进程已断开")?;
        if deadline.is_some() {
            self.offered = Some(stage);
        }
        Ok(())
    }

    fn lost_reply(&self, reason: &str) -> String {
        match self.offered {
            None => format!("stale_ref:控件核验未完成，未发出操作许可，请重新观察：{reason}"),
            Some(WriteStage::Focus) => unknown(format!(
                "焦点可能已改变，未发出执行许可，本次未提交内容写入。请查原操作号和当前目标：{reason}"
            )),
            Some(WriteStage::Execute) => unknown(format!(
                "执行许可可能已发出，无法确认动作效果。请查原操作号和当前目标，不要重放：{reason}"
            )),
        }
    }
}

fn approval_deadline(
    deadline: Instant,
    active: Option<&dyn Fn() -> bool>,
    current: impl FnOnce() -> bool,
) -> Option<Instant> {
    (Instant::now() < deadline
        && active.is_some_and(|check| check())
        && current()
        && Instant::now() < deadline)
        .then_some(deadline)
}

#[derive(Default)]
struct InterruptSlot {
    revision: u64,
    active: Option<OwnedHandle>,
}

#[derive(Clone, Default)]
pub struct WorkerInterrupt {
    slot: Arc<Mutex<InterruptSlot>>,
}

impl WorkerInterrupt {
    pub fn interrupt(&self) -> Result<(), String> {
        let child = {
            let mut slot = self.lock();
            slot.revision = slot.revision.wrapping_add(1);
            slot.active.take()
        };
        if let Some(child) = child {
            let handle = HANDLE(child.as_raw_handle());
            if let Err(error) = unsafe { TerminateProcess(handle, 1) } {
                if unsafe { WaitForSingleObject(handle, 0) } != WAIT_OBJECT_0 {
                    return Err(error.to_string());
                }
            }
        }
        Ok(())
    }

    fn lock(&self) -> MutexGuard<'_, InterruptSlot> {
        self.slot.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

struct ProcessRefs {
    prefix: String,
    snapshot: Option<String>,
}

impl ProcessRefs {
    fn new() -> Self {
        let number = NEXT_PROCESS_REF.fetch_add(1, Ordering::Relaxed);
        Self {
            prefix: format!("e{number}-"),
            snapshot: None,
        }
    }

    fn prefix_id(&self, target: &mut ElementRef) {
        target.element_id.insert_str(0, &self.prefix);
    }

    fn resolve(&self, target: &ElementRef) -> Result<ElementRef, String> {
        if self.snapshot.as_deref() != Some(target.snapshot_id.as_str()) {
            return Err(STALE_REF.into());
        }
        let element_id = target
            .element_id
            .strip_prefix(self.prefix.as_str())
            .filter(|element_id| !element_id.is_empty())
            .ok_or(STALE_REF)?;
        Ok(ElementRef {
            snapshot_id: target.snapshot_id.clone(),
            element_id: element_id.into(),
        })
    }
}

struct Process {
    requests: SyncSender<Exchange>,
    child: Child,
    thread: Option<JoinHandle<()>>,
    job: OwnedHandle,
    refs: ProcessRefs,
}

impl Process {
    fn start(command: &mut Command) -> Result<Self, String> {
        let job = job().map_err(|err| err.to_string())?;
        let mut child = command
            .creation_flags(CREATE_NO_WINDOW.0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|err| err.to_string())?;
        let setup = (|| -> Result<_, String> {
            unsafe {
                AssignProcessToJobObject(
                    HANDLE(job.as_raw_handle()),
                    HANDLE(child.as_raw_handle()),
                )
                .map_err(|err| err.to_string())?;
            }
            let mut input = child.stdin.take().ok_or("缺少控件请求管道")?;
            let mut output = BufReader::new(child.stdout.take().ok_or("缺少控件结果管道")?);
            let (requests, incoming) = mpsc::sync_channel::<Exchange>(1);
            let thread = thread::Builder::new()
                .name("uia-ipc".into())
                .spawn(move || {
                    for (query, sink) in incoming {
                        let result = exchange_ipc(&mut input, &mut output, &query, |stage| {
                            let (decision, approval) = mpsc::sync_channel(1);
                            sink.send(Ok(ExchangeEvent::WriteReady(stage, decision)))
                                .ok()?;
                            approval.recv().ok().flatten()
                        })
                        .map(ExchangeEvent::Finished);
                        let broken = result.is_err();
                        if sink.send(result).is_err() || broken {
                            break;
                        }
                    }
                })
                .map_err(|err| err.to_string())?;
            Ok((requests, thread))
        })();
        match setup {
            Ok((requests, thread)) => Ok(Self {
                requests,
                child,
                thread: Some(thread),
                job,
                refs: ProcessRefs::new(),
            }),
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                Err(error)
            }
        }
    }

    fn call(
        &mut self,
        query: Query,
        timeout: Duration,
        interrupt: &WorkerInterrupt,
        active: Option<&dyn Fn() -> bool>,
        permits: &mut Permits,
    ) -> Result<Reply, String> {
        let deadline = Instant::now().checked_add(timeout).ok_or(TIMED_OUT)?;
        if active.is_some_and(|check| !check()) {
            return Err(INTERRUPTED.into());
        }
        let (sender, receiver) = mpsc::sync_channel(1);
        let revision = {
            let slot = interrupt.lock();
            if slot.active.is_none() {
                return Err(INTERRUPTED.into());
            }
            self.requests
                .try_send((query, sender))
                .map_err(|_| "控件进程已断开")?;
            slot.revision
        };
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(TIMED_OUT.into());
            }
            let wait = if let Some(check) = active {
                if !check() {
                    return Err(INTERRUPTED.into());
                }
                remaining.min(Duration::from_millis(5))
            } else {
                remaining
            };
            match receiver.recv_timeout(wait) {
                Ok(Ok(ExchangeEvent::WriteReady(stage, decision))) => {
                    let approval = approval_deadline(deadline, active, || {
                        let slot = interrupt.lock();
                        slot.revision == revision && slot.active.is_some()
                    });
                    permits.forward(stage, approval, &decision)?;
                    if approval.is_none() {
                        let reason = if Instant::now() >= deadline {
                            TIMED_OUT
                        } else {
                            INTERRUPTED
                        };
                        return Err(reason.into());
                    }
                }
                Ok(Ok(ExchangeEvent::Finished(reply))) => {
                    if Instant::now() >= deadline {
                        return Err(TIMED_OUT.into());
                    }
                    return Ok(reply);
                }
                Ok(Err(error)) => return Err(format!("控件通信中断: {error}")),
                Err(mpsc::RecvTimeoutError::Timeout) if wait < remaining => continue,
                Err(err) => return Err(format!("控件进程未应答: {err}")),
            }
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        unsafe {
            let _ = TerminateJobObject(HANDLE(self.job.as_raw_handle()), 1);
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        let (replacement, _) = mpsc::sync_channel(0);
        drop(std::mem::replace(&mut self.requests, replacement));
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[derive(Default)]
pub struct Worker {
    process: Option<Process>,
    interrupt: WorkerInterrupt,
}

impl Worker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        let handle = self.interrupt.lock().active.take();
        drop(handle);
        self.process.take();
    }

    pub fn interrupt_handle(&self) -> WorkerInterrupt {
        self.interrupt.clone()
    }

    pub fn pid(&self) -> Option<u32> {
        self.process.as_ref().map(|process| process.child.id())
    }

    fn has_live_process(&mut self) -> Result<bool, String> {
        let Some(process) = self.process.as_mut() else {
            return Ok(false);
        };
        let active = self.interrupt.lock().active.is_some();
        if !active {
            self.reset();
            return Ok(false);
        }
        match process.child.try_wait() {
            Ok(None) => Ok(true),
            Ok(Some(_)) => {
                self.reset();
                Ok(false)
            }
            Err(error) => {
                self.reset();
                Err(error.to_string())
            }
        }
    }

    fn ensure_process(&mut self) -> Result<(), String> {
        let revision = self.interrupt.lock().revision;
        if self.has_live_process()? {
            return Ok(());
        }
        let exe = std::env::current_exe().map_err(|err| err.to_string())?;
        self.start_process(Command::new(exe).arg("uia-worker"), revision)
    }

    fn start_process(&mut self, command: &mut Command, revision: u64) -> Result<(), String> {
        let process = Process::start(command)?;
        let handle = process
            .child
            .as_handle()
            .try_clone_to_owned()
            .map_err(|error| error.to_string())?;
        {
            let mut slot = self.interrupt.lock();
            if slot.revision != revision {
                return Err(INTERRUPTED.into());
            }
            slot.active = Some(handle);
        }
        self.process = Some(process);
        Ok(())
    }

    fn exchange(
        &mut self,
        query: Query,
        timeout: Duration,
        active: Option<&dyn Fn() -> bool>,
    ) -> Result<Reply, String> {
        let uses_ref = matches!(&query, Query::Read { .. } | Query::Control { .. });
        let mut permits = Permits::default();
        let reply = match self.process.as_mut() {
            Some(process) => process.call(query, timeout, &self.interrupt, active, &mut permits),
            None => Err("控件进程未创建".into()),
        };
        let reply = if self.interrupt.lock().active.is_none() {
            Err(INTERRUPTED.into())
        } else {
            reply
        };
        if reply.is_err() {
            self.reset();
        }
        if uses_ref {
            reply.map_err(|reason| permits.lost_reply(&reason))
        } else {
            reply
        }
    }

    fn call(&mut self, query: Query, timeout: Duration) -> Result<Reply, String> {
        match self.exchange(query, timeout, None)? {
            Reply::Rejected(reason) => Err(reason),
            reply => Ok(reply),
        }
    }

    pub fn ping(&mut self, timeout: Duration) -> Result<(), String> {
        self.ensure_process()?;
        match self.call(Query::Ping, timeout)? {
            Reply::Ready => Ok(()),
            _ => Err("控件进程握手异常".into()),
        }
    }

    pub fn inspect(
        &mut self,
        snapshot: &str,
        limit: usize,
        timeout: Duration,
    ) -> Result<Inspection, String> {
        self.ensure_process()?;
        if let Some(process) = self.process.as_mut() {
            process.refs.snapshot = None;
        }
        match self.call(
            Query::Inspect {
                snapshot: snapshot.into(),
                limit,
            },
            timeout,
        )? {
            Reply::Snapshot(mut value) => {
                let refs = &mut self.process.as_mut().ok_or("控件进程未创建")?.refs;
                for element in &mut value.1 {
                    refs.prefix_id(&mut element.element_ref);
                }
                refs.snapshot = Some(snapshot.into());
                Ok(value)
            }
            _ => Err("控件快照响应异常".into()),
        }
    }

    pub fn read(
        &mut self,
        target: &ElementRef,
        require_focus: bool,
        timeout: Duration,
    ) -> Result<String, String> {
        if !self.has_live_process()? {
            return Err(STALE_REF.into());
        }
        let target = self
            .process
            .as_ref()
            .ok_or(STALE_REF)?
            .refs
            .resolve(target)?;
        match self.call(
            Query::Read {
                target,
                require_focus,
            },
            timeout,
        )? {
            Reply::Text(value) => Ok(value),
            _ => Err("控件读回响应异常".into()),
        }
    }

    pub fn control(
        &mut self,
        target: &ElementRef,
        operation: (&str, Option<&str>),
        before: Option<&BeforeCondition>,
        expect: Option<&ExpectCondition>,
        timeout: Duration,
        active: &dyn Fn() -> bool,
    ) -> Result<Evidence, String> {
        let (action, value) = operation;
        if timeout.is_zero() {
            return Err("busy:控件操作预算已用完，未发出操作许可".into());
        }
        if !self
            .has_live_process()
            .map_err(|reason| Permits::default().lost_reply(&reason))?
        {
            return Err(STALE_REF.into());
        }
        let target = self
            .process
            .as_ref()
            .ok_or(STALE_REF)?
            .refs
            .resolve(target)?;
        let query = Query::Control {
            request_id: NEXT_CONTROL_REQUEST
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |number| {
                    number.checked_add(1)
                })
                .map_err(|_| "failed_no_effect:控件请求编号耗尽，未发出操作许可")?,
            target,
            action: action.into(),
            value: value.map(str::to_owned),
            before: before.cloned(),
            expect: expect.cloned(),
        };
        match self.exchange(query, timeout, Some(active))? {
            Reply::Controlled(evidence) => Ok(evidence),
            Reply::Rejected(reason) => Err(reason),
            _ => unreachable!("exchange_ipc 核对了动作响应类型"),
        }
    }

    pub fn probe(
        &mut self,
        point: Option<[i32; 2]>,
        timeout: Duration,
    ) -> Result<UiElementSummary, String> {
        if timeout.is_zero() {
            return Err("busy:控件探测预算已用完".into());
        }
        let unavailable = |reason| format!("busy:控件探测未完成：{reason}");
        self.ensure_process().map_err(unavailable)?;
        match self
            .exchange(Query::Probe { point }, timeout, None)
            .map_err(unavailable)?
        {
            Reply::Probed(summary) => Ok(summary),
            Reply::Rejected(reason) => Err(reason),
            _ => unreachable!("exchange_ipc 核对了探测响应类型"),
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.reset();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_frame_is_not_an_empty_success() {
        let mut input = &b"\"Ready\""[..];
        assert!(receive::<Reply>(&mut input).is_err());
        let mut output = Vec::new();
        send(&mut output, &Reply::Text("春天\n来了".into())).unwrap();
        assert!(
            matches!(receive(&mut &output[..]),Ok(Some(Reply::Text(text))) if text == "春天\n来了")
        );
    }

    fn control_query(request_id: u64, action: &str) -> Query {
        Query::Control {
            request_id,
            target: ElementRef::parse("@s1:e1").unwrap(),
            action: action.into(),
            value: None,
            before: None,
            expect: None,
        }
    }

    fn sent_decision(outgoing: &[u8]) -> WriteDecision {
        let mut sent = outgoing;
        assert!(receive::<Query>(&mut sent).unwrap().is_some());
        let decision = receive::<WriteDecision>(&mut sent).unwrap().unwrap();
        assert!(sent.is_empty());
        decision
    }

    #[test]
    fn lost_reply_uses_the_last_positive_permit_forwarded() {
        let mut permits = Permits::default();
        let (sender, receiver) = mpsc::sync_channel(1);
        let deadline = Some(Instant::now() + Duration::from_secs(5));
        assert!(permits.lost_reply(TIMED_OUT).starts_with("stale_ref:"));
        permits.forward(WriteStage::Focus, None, &sender).unwrap();
        assert_eq!(receiver.try_recv().unwrap(), None);
        assert!(permits.lost_reply(INTERRUPTED).starts_with("stale_ref:"));

        permits
            .forward(WriteStage::Focus, deadline, &sender)
            .unwrap();
        assert_eq!(receiver.try_recv().unwrap(), deadline);
        permits.forward(WriteStage::Execute, None, &sender).unwrap();
        assert_eq!(receiver.try_recv().unwrap(), None);
        let focus_only = permits.lost_reply(INTERRUPTED);
        assert!(focus_only.starts_with("unknown:"));
        assert!(focus_only.contains("焦点可能已改变"));
        assert!(focus_only.contains("未发出执行许可"));

        permits
            .forward(WriteStage::Execute, deadline, &sender)
            .unwrap();
        assert_eq!(receiver.try_recv().unwrap(), deadline);
        let after_execute = permits.lost_reply(TIMED_OUT);
        assert!(after_execute.starts_with("unknown:"));
        assert!(!after_execute.contains("未提交内容写入"));
    }

    #[test]
    fn disconnected_permit_receiver_has_not_received_permission() {
        let mut permits = Permits::default();
        let (sender, receiver) = mpsc::sync_channel(1);
        drop(receiver);
        assert!(permits
            .forward(WriteStage::Execute, Some(Instant::now()), &sender)
            .is_err());
        assert!(permits.lost_reply(INTERRUPTED).starts_with("stale_ref:"));
    }

    #[test]
    fn wrong_request_and_read_only_queries_never_receive_write_approval() {
        let cases = [
            (control_query(8, "invoke"), 7, WriteStage::Execute),
            (control_query(8, "invoke"), 8, WriteStage::Focus),
            (control_query(8, "check"), 8, WriteStage::Execute),
            (Query::Probe { point: None }, 8, WriteStage::Execute),
            (
                Query::Read {
                    target: ElementRef::parse("@s1:e1").unwrap(),
                    require_focus: false,
                },
                8,
                WriteStage::Execute,
            ),
        ];
        for (query, request_id, stage) in cases {
            let mut replies = Vec::new();
            send(&mut replies, &Reply::WriteReady { request_id, stage }).unwrap();
            let mut outgoing = Vec::new();
            let result = exchange_ipc(&mut outgoing, &mut replies.as_slice(), &query, |_| {
                panic!("不应请求写入许可")
            });
            assert!(result.is_err());
            if matches!(query, Query::Control { .. }) {
                assert!(outgoing.starts_with(b"{\"ControlV2\":"));
            }
            let mut sent = outgoing.as_slice();
            assert!(receive::<Query>(&mut sent).unwrap().is_some());
            assert!(sent.is_empty());
        }
    }

    #[test]
    fn write_cannot_report_success_without_first_asking_but_check_can() {
        let mut replies = Vec::new();
        send(&mut replies, &Reply::Controlled(Evidence::default())).unwrap();
        for (action, ok) in [("invoke", false), ("check", true)] {
            let result = exchange_ipc(
                &mut Vec::new(),
                &mut replies.as_slice(),
                &control_query(8, action),
                |_| panic!("不应请求写入许可"),
            );
            assert_eq!(result.is_ok(), ok);
        }
    }

    #[test]
    fn focus_permission_alone_cannot_confirm_a_value_write() {
        let mut replies = Vec::new();
        send(
            &mut replies,
            &Reply::WriteReady {
                request_id: 9,
                stage: WriteStage::Focus,
            },
        )
        .unwrap();
        send(&mut replies, &Reply::Controlled(Evidence::default())).unwrap();
        let result = exchange_ipc(
            &mut Vec::new(),
            &mut replies.as_slice(),
            &control_query(9, "set_value"),
            |_| Some(Instant::now() + Duration::from_secs(5)),
        );
        assert!(result.is_err());
    }

    #[test]
    fn takeover_before_ready_sends_stop_and_cannot_confirm_a_write() {
        let mut replies = Vec::new();
        send(
            &mut replies,
            &Reply::WriteReady {
                request_id: 9,
                stage: WriteStage::Execute,
            },
        )
        .unwrap();
        send(&mut replies, &Reply::Controlled(Evidence::default())).unwrap();
        let mut outgoing = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        let active = std::cell::Cell::new(true);
        let check = || active.get();
        assert!(approval_deadline(deadline, Some(&check), || true).is_some());
        assert!(approval_deadline(deadline, Some(&check), || false).is_none());
        let result = exchange_ipc(
            &mut outgoing,
            &mut replies.as_slice(),
            &control_query(9, "invoke"),
            |_| {
                active.set(false);
                approval_deadline(deadline, Some(&check), || true)
            },
        );
        assert!(result.is_err());
        let decision = sent_decision(&outgoing);
        assert_eq!(decision.request_id, 9);
        assert!(decision.remaining.is_none());
    }

    #[test]
    fn address_focus_needs_a_separate_permit_and_cannot_confirm_value_on_takeover() {
        for takeover in [false, true] {
            let mut replies = Vec::new();
            for stage in [WriteStage::Focus, WriteStage::Execute] {
                send(
                    &mut replies,
                    &Reply::WriteReady {
                        request_id: 9,
                        stage,
                    },
                )
                .unwrap();
            }
            send(&mut replies, &Reply::Controlled(Evidence::default())).unwrap();
            let mut outgoing = Vec::new();
            let mut checks = 0;
            let result = exchange_ipc(
                &mut outgoing,
                &mut replies.as_slice(),
                &control_query(9, "set_value"),
                |_| {
                    checks += 1;
                    (!takeover || checks == 1).then(|| Instant::now() + Duration::from_secs(5))
                },
            );
            assert_eq!(checks, 2);
            assert_eq!(result.is_ok(), !takeover);
            let mut sent = outgoing.as_slice();
            assert!(receive::<Query>(&mut sent).unwrap().is_some());
            let focus = receive::<WriteDecision>(&mut sent).unwrap().unwrap();
            let value = receive::<WriteDecision>(&mut sent).unwrap().unwrap();
            assert!(sent.is_empty());
            assert_eq!(focus.stage, WriteStage::Focus);
            assert!(focus.remaining.is_some());
            assert_eq!(value.stage, WriteStage::Execute);
            assert_eq!(value.remaining.is_some(), !takeover);
        }
    }

    #[test]
    fn queued_and_delivered_late_approvals_both_expire() {
        let mut replies = Vec::new();
        send(
            &mut replies,
            &Reply::WriteReady {
                request_id: 10,
                stage: WriteStage::Execute,
            },
        )
        .unwrap();
        send(&mut replies, &Reply::Rejected("已停止".into())).unwrap();
        let mut outgoing = Vec::new();
        let expired = Instant::now();
        assert!(matches!(
            exchange_ipc(
                &mut outgoing,
                &mut replies.as_slice(),
                &control_query(10, "select"),
                |_| Some(expired),
            ),
            Ok(Reply::Rejected(_))
        ));
        assert!(sent_decision(&outgoing).remaining.is_none());

        let remaining = Duration::from_millis(15);
        let ready_at = Instant::now();
        let deadline = ready_at + remaining;
        for (now, accepted) in [(ready_at, Some(deadline)), (deadline, None)] {
            let decision = WriteDecision {
                request_id: 10,
                stage: WriteStage::Execute,
                remaining: Some(remaining),
            };
            assert_eq!(
                decision
                    .accepted_until(10, WriteStage::Execute, ready_at, now)
                    .unwrap(),
                accepted
            );
        }
        let old_decision = WriteDecision {
            request_id: 9,
            stage: WriteStage::Execute,
            remaining: Some(remaining),
        };
        assert!(old_decision
            .accepted_until(10, WriteStage::Execute, ready_at, ready_at)
            .is_err());
        let focus_decision = WriteDecision {
            request_id: 10,
            stage: WriteStage::Focus,
            remaining: Some(remaining),
        };
        assert!(focus_decision
            .accepted_until(10, WriteStage::Execute, ready_at, ready_at)
            .is_err());
        let mut empty: &[u8] = &[];
        assert!(request_write(&mut empty, &mut Vec::new(), 10, WriteStage::Execute).is_err());
    }

    #[test]
    fn duplicate_ready_and_replayed_control_do_not_repeat_the_exchange() {
        let mut replies = Vec::new();
        let mut requests = Vec::new();
        for _ in 0..2 {
            send(
                &mut replies,
                &Reply::WriteReady {
                    request_id: 11,
                    stage: WriteStage::Execute,
                },
            )
            .unwrap();
            send(&mut requests, &control_query(11, "invoke")).unwrap();
        }

        let mut outgoing = Vec::new();
        let result = exchange_ipc(
            &mut outgoing,
            &mut replies.as_slice(),
            &control_query(11, "invoke"),
            |_| Some(Instant::now() + Duration::from_secs(5)),
        );
        assert!(result.is_err());
        let decision = sent_decision(&outgoing);
        assert_eq!(decision.request_id, 11);
        assert!(decision.remaining.is_some());

        let mut outgoing = Vec::new();
        assert!(serve_worker(&mut requests.as_slice(), &mut outgoing).is_err());
        let mut sent = outgoing.as_slice();
        assert!(matches!(
            receive::<Reply>(&mut sent),
            Ok(Some(Reply::Rejected(reason))) if reason == STALE_REF
        ));
        assert!(sent.is_empty());
    }

    fn blocked_worker() -> Worker {
        let root = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap());
        let mut command = Command::new(root.join("System32").join("findstr.exe"));
        command.args(["/X", "aerodesk-no-match"]);
        let mut worker = Worker::new();
        worker.start_process(&mut command, 0).unwrap();
        worker
    }

    #[test]
    fn timeout_reaps_only_our_blocked_child() {
        let mut worker = blocked_worker();
        let started = std::time::Instant::now();
        assert!(worker.ping(Duration::from_millis(120)).is_err());
        assert!(started.elapsed() >= Duration::from_millis(100));
        assert_eq!(worker.pid(), None);
    }

    #[test]
    fn interrupt_ends_blocked_ipc_before_worker_reset() {
        let worker = blocked_worker();
        let process = worker.process.as_ref().unwrap();
        let child = process.child.as_handle().try_clone_to_owned().unwrap();
        let (sender, receiver) = mpsc::sync_channel(1);
        assert!(process.requests.try_send((Query::Ping, sender)).is_ok());

        let interrupt = worker.interrupt_handle();
        thread::spawn(move || interrupt.interrupt())
            .join()
            .unwrap()
            .unwrap();

        assert_eq!(
            unsafe { WaitForSingleObject(HANDLE(child.as_raw_handle()), 5_000) },
            WAIT_OBJECT_0
        );
        assert!(receiver
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .is_err());
    }

    #[test]
    fn reusing_snapshot_id_does_not_reuse_old_process_refs() {
        let mut previous = ProcessRefs::new();
        previous.snapshot = Some("s1".into());
        let local = ElementRef::parse("@s1:e1").unwrap();
        let mut old = local.clone();
        previous.prefix_id(&mut old);
        assert_eq!(previous.resolve(&old).unwrap(), local);

        let mut replacement = ProcessRefs::new();
        replacement.snapshot = previous.snapshot;
        assert_eq!(replacement.resolve(&old).unwrap_err(), STALE_REF);
        let mut fresh = local.clone();
        replacement.prefix_id(&mut fresh);
        assert_eq!(replacement.resolve(&fresh).unwrap(), local);
    }

    #[test]
    fn probe_placeholder_does_not_resolve_even_with_the_same_snapshot_id() {
        let mut refs = ProcessRefs::new();
        refs.snapshot = Some("probe".into());
        let placeholder = ElementRef::parse("@probe:unbound").unwrap();
        assert_eq!(refs.resolve(&placeholder).unwrap_err(), STALE_REF);
    }
}
