#[cfg(windows)]
fn main() {
    use aerodesk_protocol::ElementRef;
    use aerodesk_uia::{run_worker, Worker, WorkerInterrupt};
    use std::ffi::OsStr;
    use std::sync::{mpsc, Mutex};
    use std::thread;
    use std::time::Duration;

    if std::env::args_os().nth(1).as_deref() == Some(OsStr::new("uia-worker")) {
        run_worker().expect("控件子进程协议失败");
        return;
    }

    fn assert_shared<T: Clone + Send + Sync>() {}
    assert_shared::<WorkerInterrupt>();

    let timeout = Duration::from_secs(5);
    let reader = Mutex::new(Worker::new());
    let mut worker = reader.lock().unwrap();
    let interrupt = worker.interrupt_handle();
    worker.ping(timeout).expect("首次启动失败");

    let stopper = interrupt.clone();
    let (done, result) = mpsc::sync_channel(1);
    let thread = thread::spawn(move || done.send(stopper.interrupt()).unwrap());
    result
        .recv_timeout(timeout)
        .expect("中断不能等待业务锁")
        .expect("中断失败");
    thread.join().unwrap();

    let restart = std::time::Instant::now();
    worker.ping(timeout).expect("中断后首次握手应直接重建");
    eprintln!(
        "控件子进程中断后，下一次请求重建并握手耗时 {:?}",
        restart.elapsed()
    );
    let previous = ElementRef::parse("@previous:e1").unwrap();
    let error = worker.read(&previous, false, timeout).unwrap_err();
    assert!(error.starts_with("stale_ref:"), "{error}");

    interrupt
        .interrupt()
        .expect("同一控制句柄应能中断重建后的进程");
    let error = worker.read(&previous, false, timeout).unwrap_err();
    assert!(error.starts_with("stale_ref:"), "{error}");
    assert_eq!(worker.pid(), None, "读旧引用不能启动新进程");
}

#[cfg(not(windows))]
fn main() {}
