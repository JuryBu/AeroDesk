use super::*;
use aerodesk_protocol::{
    ActionEffect, ActionPhase, Evidence, ImagePayload, LaunchAppRequest, LaunchAppResult,
    MouseButton, ObserveView, ResolvedActStep, ResolvedScreenPoint, ResolvedTarget,
    StepExecutionOutcome, WindowsRequest, WindowsResult, ZoomRequest, ZoomResult,
    PHASE1B_FULL_CAPABILITIES,
};
use std::path::PathBuf;

const APP: &str = "aerodesk-fixture-editor.exe";
const DOCUMENT: &str = r"C:\AeroDesk Fixture\未发送的草稿.txt";
const WINDOW_ID: &str = "w7";
const IMAGE_SNAPSHOT_ID: &str = "s7";
const FRAME_IMAGE_ID: &str = "fixture-frame";
const CROP_IMAGE_ID: &str = "fixture-crop";
const CROP_REGION: [i32; 4] = [1, 1, 2, 2];
const FRAME_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAQAAAADCAAAAACRn/EaAAAAGklEQVR4AQEPAPD/AAoUHigAMjxGUABaZG54EBMDDbUkqw8AAAAASUVORK5CYII=";
const CROP_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAAAAABX3VL4AAAAEUlEQVR4AQEGAPn/ADxGAGRuA4ABVbxURUYAAAAASUVORK5CYII=";

struct SimulatedDesktop {
    editor: SimNotepadBackend,
    launches: Mutex<Vec<LaunchAppRequest>>,
    observed: AtomicUsize,
    clicks: Mutex<Vec<ResolvedScreenPoint>>,
}

impl SimulatedDesktop {
    fn new() -> Self {
        Self {
            editor: SimNotepadBackend::new(),
            launches: Mutex::default(),
            observed: AtomicUsize::new(0),
            clicks: Mutex::default(),
        }
    }

    fn window() -> WindowSummary {
        WindowSummary {
            window_id: WINDOW_ID.into(),
            hwnd: 1001,
            pid: 5555,
            app: APP.into(),
            title: "隔离草稿编辑器".into(),
            focused: true,
            bounds: [-400, 80, 8, 9],
        }
    }
}

impl DesktopBackend for SimulatedDesktop {
    fn ocr_available(&self) -> bool {
        false
    }

    fn capabilities(&self) -> Vec<String> {
        PHASE1B_FULL_CAPABILITIES
            .iter()
            .map(|capability| (*capability).into())
            .collect()
    }

    fn launch_app(
        &self,
        request: &LaunchAppRequest,
        control_epoch: u64,
        disconnect: &DisconnectSignal,
    ) -> LaunchAppResult {
        assert!(!disconnect.is_triggered());
        self.launches.lock().unwrap().push(request.clone());
        LaunchAppResult {
            ok: true,
            skill_hints: Vec::new(),
            phase: ActionPhase::Succeeded,
            effect: ActionEffect::Confirmed,
            window: Some(Self::window()),
            reused: false,
            control_epoch: Some(control_epoch),
            code: None,
            message: None,
            next: None,
            owner: None,
        }
    }

    fn list_windows(&self, request: &WindowsRequest, control_epoch: u64) -> WindowsResult {
        assert_eq!(request.query.as_deref(), Some(APP));
        assert_eq!(self.launches.lock().unwrap().len(), 1);
        WindowsResult {
            ok: true,
            skill_hints: Vec::new(),
            windows: vec![Self::window()],
            tray_items: Vec::new(),
            control_epoch: Some(control_epoch),
            code: None,
            message: None,
            next: None,
            owner: None,
        }
    }

    fn observe(&self, request: &ObserveRequest, control_epoch: u64) -> ObserveResult {
        assert_eq!(request.window_id.as_deref(), Some(WINDOW_ID));
        self.observed.fetch_add(1, Ordering::SeqCst);
        let mut observed = self.editor.observe(request, control_epoch);
        observed.window = Some(Self::window());
        if request.view == ObserveView::Image {
            observed.snapshot_id = Some(IMAGE_SNAPSHOT_ID.into());
            observed.elements.clear();
            observed.image = Some(ImagePayload {
                image_id: FRAME_IMAGE_ID.into(),
                mime_type: "image/png".into(),
                width: 4,
                height: 3,
                virtual_origin: [-400, 80],
                scale: [2.0, 3.0],
                data_base64: FRAME_PNG.into(),
            });
        } else {
            observed.elements[0].bounds = [-398, 83, 4, 6];
            observed.elements[0].focused = !self.clicks.lock().unwrap().is_empty();
        }
        observed
    }

    fn zoom(&self, request: &ZoomRequest, control_epoch: u64) -> ZoomResult {
        assert_eq!(request.snapshot_id, IMAGE_SNAPSHOT_ID);
        assert_eq!(request.region, CROP_REGION);
        ZoomResult {
            ok: true,
            copied_to_clipboard: false,
            snapshot_id: Some(request.snapshot_id.clone()),
            control_epoch: Some(control_epoch),
            image: Some(ImagePayload {
                image_id: CROP_IMAGE_ID.into(),
                mime_type: "image/png".into(),
                width: 2,
                height: 2,
                virtual_origin: [-398, 83],
                scale: [2.0, 3.0],
                data_base64: CROP_PNG.into(),
            }),
            ocr_text: None,
            code: None,
            message: None,
            next: None,
            owner: None,
        }
    }

    fn check_hard_forbidden(&self, _target: &OperationTarget) -> Option<String> {
        None
    }

    fn execute_type_text(
        &self,
        target: &ElementRef,
        text: &str,
        before: Option<&BeforeCondition>,
        expect: Option<&ExpectCondition>,
        control_epoch: u64,
        disconnect: &DisconnectSignal,
    ) -> TypeTextExecutionOutcome {
        self.editor
            .execute_type_text(target, text, before, expect, control_epoch, disconnect)
    }

    fn execute_step(
        &self,
        step: &ResolvedActStep,
        control_epoch: u64,
        disconnect: &DisconnectSignal,
    ) -> StepExecutionOutcome {
        match step {
            ResolvedActStep::Click {
                target: ResolvedTarget::ScreenPoint(point),
                button: MouseButton::Left,
                count: 1,
                prefer_control: false,
                ..
            } => {
                assert!(!disconnect.is_triggered());
                self.clicks.lock().unwrap().push(point.clone());
                StepExecutionOutcome::Confirmed {
                    evidence: Evidence {
                        check: Some("fixture_focus".into()),
                        matched: Some(true),
                        ..Evidence::default()
                    },
                }
            }
            _ => self.editor.execute_step(step, control_epoch, disconnect),
        }
    }

    fn emergency_stop_and_release_keys(&self, _new_epoch: u64) {}

    fn set_glow_state(&self, state: GlowVisualState) {
        self.editor.set_glow_state(state);
    }
}

struct TestDataDir(PathBuf);

impl Drop for TestDataDir {
    fn drop(&mut self) {
        let removed = std::fs::remove_dir_all(&self.0);
        if !thread::panicking() {
            removed.unwrap();
        }
    }
}

fn with_simulated_pipe(
    backend: Arc<SimulatedDesktop>,
    exercise: impl FnOnce(&DataPaths, Arc<WinPipeClient>) -> Bridge,
) {
    struct StopOnDrop(Arc<AtomicBool>);

    impl Drop for StopOnDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    let root = std::env::temp_dir().join(format!("aerodesk-phase1b-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&root).unwrap();
    let directory = TestDataDir(root);
    let paths = DataPaths::from_root(&directory.0);
    let dispatcher = Arc::new(DaemonDispatcher::new(
        DaemonConfig::default(),
        MinimalPolicy::default(),
        Arc::new(LocalTestMutexProvider::new()),
        OperationLedger::load_or_new(&paths.ledger_file),
        backend.clone(),
    ));
    let (listener, client) = PipeListener::isolated().unwrap();
    let client = Arc::new(client);
    thread::scope(|scope| {
        let shutdown = Arc::new(AtomicBool::new(false));
        let daemon_shutdown = shutdown.clone();
        let daemon = scope
            .spawn(move || crate::windows_daemon::serve(listener, dispatcher, daemon_shutdown));
        let _stop_on_failure = StopOnDrop(shutdown);
        let mut bridge = exercise(&paths, client.clone());
        send_shutdown_command(client.as_ref(), &paths, WAIT).unwrap();
        daemon.join().unwrap().unwrap();

        let offline = bridge.call("desktop_status", json!({}));
        assert_eq!(offline["ok"], false, "{offline}");
        assert_eq!(offline["online"], false, "{offline}");
        assert_eq!(offline["code"], "daemon_offline", "{offline}");
        assert_eq!(offline["capabilities"], json!([]));
        assert_eq!(
            std::fs::read_to_string(&paths.stopped_marker_file).unwrap(),
            "stopped_by_user\n"
        );
        bridge.end();
    });
    assert_eq!(
        *backend.editor.glow.lock().unwrap(),
        GlowVisualState::Hidden
    );
}

#[test]
fn real_pipe_launch_reply_lost_reopen_checks_original_without_resending() {
    let backend = Arc::new(SimulatedDesktop::new());
    let forwarded = Arc::new(AtomicUsize::new(0));
    let operation_id = "fixture-launch-lost";
    with_simulated_pipe(backend.clone(), |paths, client| {
        let factory = Arc::new(Fault {
            client,
            cut: Mutex::new(Some(Cut::AfterRead)),
            forwarded: forwarded.clone(),
        });
        let mut bridge = Bridge::start(factory.clone(), paths, "fixture-recovery");
        let lost = bridge.call(
            "desktop_launch_app",
            json!({"operation_id":operation_id, "app":APP, "reuse_existing":false}),
        );
        assert_eq!(lost["ok"], false, "{lost}");
        assert_eq!(lost["operation_id"], operation_id, "{lost}");
        assert_eq!(lost["phase"], "unknown", "{lost}");
        assert_eq!(lost["effect"], "unverified", "{lost}");
        assert_eq!(lost["code"], "outcome_unknown", "{lost}");
        assert_eq!(forwarded.load(Ordering::SeqCst), 1);
        assert_eq!(backend.launches.lock().unwrap().len(), 1);
        bridge.end();

        let mut reopened = Bridge::start(factory, paths, "fixture-recovery");
        let status = reopened.call("desktop_status", json!({"operation_id":operation_id}));
        assert_eq!(status["ok"], true, "{status}");
        assert_eq!(status["online"], true, "{status}");
        assert!(status.get("pending_operations").is_none(), "{status}");
        let recovered = &status["operation"];
        assert_eq!(recovered["ok"], true, "{status}");
        assert_eq!(recovered["operation_id"], operation_id);
        assert_eq!(recovered["phase"], "succeeded");
        assert_eq!(recovered["effect"], "confirmed");
        assert_eq!(recovered["completed"], 1);
        assert_eq!(recovered["execution_attempts"], 1);
        assert_eq!(recovered["evidence"]["check"], "window_ready");
        assert_eq!(recovered["evidence"]["matched"], true);
        reopened
    });
    assert_eq!(forwarded.load(Ordering::SeqCst), 1);
    let launches = backend.launches.lock().unwrap();
    assert_eq!(launches.len(), 1);
    assert_eq!(launches[0].operation_id, operation_id);
    assert_eq!(launches[0].app, APP);
}

fn assert_image_reply(reply: &Value, image_id: &str, size: [u32; 2], origin: [i32; 2], data: &str) {
    let content = reply["content"].as_array().unwrap();
    assert_eq!(content.len(), 2, "{reply}");
    assert_eq!(content[0]["type"], "text");
    assert_eq!(
        content[1],
        json!({"type":"image", "mimeType":"image/png", "data":data})
    );
    let result = &reply["structuredContent"];
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(
        result["image"],
        json!({
            "image_id":image_id, "mime_type":"image/png", "width":size[0], "height":size[1],
            "virtual_origin":origin, "scale":[2.0, 3.0]
        })
    );
}

#[test]
fn occupied_desktop_denies_window_observation_and_action_on_a_second_pipe() {
    let backend = Arc::new(SimulatedDesktop::new());
    with_simulated_pipe(backend.clone(), |paths, client| {
        let mut owner = Bridge::start(client.clone(), paths, "primary");
        let request = json!({"view":"image","window_id":WINDOW_ID});
        let seen = owner.call("desktop_observe", request.clone());
        assert_eq!(seen["ok"], true, "{seen}");
        let mut other = Bridge::start(client, paths, "contender");
        for (method, arguments) in [
            ("desktop_windows", json!({"query":APP})),
            ("desktop_observe", request.clone()),
            (
                "desktop_act_batch",
                json!({
                    "operation_id":"competing-focus",
                    "steps":[{"action":"focus","window_id":WINDOW_ID}],
                    "post_observe":"image"
                }),
            ),
        ] {
            let started = std::time::Instant::now();
            let reply = other.call_reply(method, arguments);
            let result = &reply["structuredContent"];
            assert_eq!(result["code"], "busy", "{method}: {result}");
            assert_eq!(result["ok"], false);
            assert_eq!(result["execution_attempts"].as_u64().unwrap_or(0), 0);
            for name in ["image", "window", "snapshot_id", "post_observe"] {
                assert!(result[name].is_null(), "{method}: {name}");
            }
            for name in ["windows", "tray_items", "elements", "skill_hints"] {
                assert!(
                    result[name].as_array().is_none_or(Vec::is_empty),
                    "{method}: {name}"
                );
            }
            assert!(reply["content"]
                .as_array()
                .unwrap()
                .iter()
                .all(|block| block["type"] != "image"));
            assert!(!reply.to_string().contains(APP));
            eprintln!(
                "{method}: busy in {:?}, no payload or input",
                started.elapsed()
            );
        }
        other.end();
        assert_eq!(backend.observed.load(Ordering::SeqCst), 1);
        assert!(backend.clicks.lock().unwrap().is_empty());
        assert!(backend.launches.lock().unwrap().is_empty());
        let again = owner.call("desktop_observe", request);
        assert_eq!(again["ok"], true, "{again}");
        assert_eq!(again["control_epoch"], seen["control_epoch"]);
        assert_eq!(
            owner.call("desktop_control", json!({"action":"release"}))["ok"],
            true
        );
        owner
    });
}

#[test]
fn real_pipe_phase1b_lists_eight_tools_and_reads_back_one_conditional_draft() {
    let backend = Arc::new(SimulatedDesktop::new());
    with_simulated_pipe(backend.clone(), |paths, client| {
        let mut bridge = Bridge::start(client, paths, "fixture-desktop");
        let listed = bridge.exchange(3, "tools/list", json!({}));
        let tools = listed["tools"].as_array().unwrap();
        let mut names: Vec<_> = tools
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        names.sort_unstable();
        assert_eq!(
            names.as_slice(),
            &[
                "desktop_act_batch",
                "desktop_control",
                "desktop_launch_app",
                "desktop_observe",
                "desktop_skill",
                "desktop_status",
                "desktop_windows",
                "desktop_zoom",
            ]
        );
        let launch_tool = tools
            .iter()
            .find(|tool| tool["name"] == "desktop_launch_app")
            .unwrap();
        let mut required: Vec<_> = launch_tool["inputSchema"]["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|field| field.as_str().unwrap())
            .collect();
        required.sort_unstable();
        assert_eq!(required.as_slice(), &["app", "operation_id"]);

        for invalid in [
            json!({"app":APP}),
            json!({"operation_id":"  ", "app":APP}),
            json!({"operation_id":"fixture-launch-switch", "app":APP, "document":"/fixture-switch"}),
        ] {
            let denied = bridge.call("desktop_launch_app", invalid);
            assert_eq!(denied["ok"], false, "{denied}");
            assert_eq!(denied["phase"], "failed", "{denied}");
            assert_eq!(denied["effect"], "none", "{denied}");
            assert_eq!(denied["code"], "invalid_params", "{denied}");
            assert!(denied.get("window").is_none(), "{denied}");
        }
        assert!(backend.launches.lock().unwrap().is_empty());

        let launched = bridge.call(
            "desktop_launch_app",
            json!({"operation_id":"fixture-launch", "app":APP, "document":DOCUMENT, "reuse_existing":false}),
        );
        assert_eq!(launched["ok"], true, "{launched}");
        assert_eq!(launched["phase"], "succeeded", "{launched}");
        assert_eq!(launched["effect"], "confirmed", "{launched}");
        assert_eq!(launched["reused"], false, "{launched}");
        assert_eq!(launched["window"], json!(SimulatedDesktop::window()));
        {
            let launches = backend.launches.lock().unwrap();
            assert_eq!(launches.len(), 1);
            assert_eq!(launches[0].operation_id, "fixture-launch");
            assert_eq!(launches[0].app, APP);
            assert_eq!(launches[0].document.as_deref(), Some(DOCUMENT));
        }

        let windows = bridge.call("desktop_windows", json!({"query":APP}));
        assert_eq!(windows["ok"], true, "{windows}");
        assert_eq!(windows["windows"], json!([launched["window"]]));
        let window_id = windows["windows"][0]["window_id"].as_str().unwrap();
        let frame = bridge.call_reply(
            "desktop_observe",
            json!({"window_id":window_id, "view":"image"}),
        );
        assert_image_reply(&frame, FRAME_IMAGE_ID, [4, 3], [-400, 80], FRAME_PNG);
        let observed = &frame["structuredContent"];
        assert_eq!(observed["window"], launched["window"]);
        assert_eq!(observed["snapshot_id"], IMAGE_SNAPSHOT_ID);
        let frame_epoch = observed["control_epoch"].as_u64().unwrap();
        let missing_frame = bridge.call(
            "desktop_zoom",
            json!({"snapshot_id":"fixture-missing-frame", "region":CROP_REGION}),
        );
        assert_eq!(missing_frame["ok"], false, "{missing_frame}");
        assert_eq!(missing_frame["code"], "stale_ref", "{missing_frame}");
        assert!(missing_frame.get("image").is_none(), "{missing_frame}");

        let crop = bridge.call_reply(
            "desktop_zoom",
            json!({"snapshot_id":observed["snapshot_id"], "region":CROP_REGION}),
        );
        assert_image_reply(&crop, CROP_IMAGE_ID, [2, 2], [-398, 83], CROP_PNG);
        let cropped = &crop["structuredContent"];
        assert_eq!(cropped["snapshot_id"], observed["snapshot_id"]);
        assert_eq!(cropped["control_epoch"], frame_epoch);
        assert_eq!(backend.observed.load(Ordering::SeqCst), 1);

        let located = bridge.call("desktop_act_batch", json!({
            "operation_id":"fixture-locate", "steps":[{"action":"click","button":"left","count":1,
            "target":{"image_id":cropped["image"]["image_id"],"x":1,"y":1}}]
        }));
        assert_eq!(located["phase"], "succeeded", "{located}");
        assert_eq!(located["completed"], 1, "{located}");
        assert_eq!(located["evidence"]["matched"], true, "{located}");
        assert_eq!(
            backend.clicks.lock().unwrap().as_slice(),
            &[ResolvedScreenPoint {
                x: -396,
                y: 86,
                image_id: CROP_IMAGE_ID.into(),
                snapshot_id: IMAGE_SNAPSHOT_ID.into(),
            }]
        );

        let read_editor = |bridge: &mut Bridge| {
            let seen = bridge.call(
                "desktop_observe",
                json!({"window_id":window_id, "view":"tree"}),
            );
            assert_eq!(seen["ok"], true, "{seen}");
            assert_eq!(seen["window"], launched["window"]);
            let elements = seen["elements"].as_array().unwrap();
            assert_eq!(elements.len(), 1, "{seen}");
            assert_eq!(elements[0]["editable"], true, "{seen}");
            assert_eq!(elements[0]["focused"], true, "{seen}");
            elements[0].clone()
        };
        let editor = read_editor(&mut bridge);
        assert_eq!(editor["value_preview"], "");
        let draft = "春天来了，留在草稿。";
        let write_draft = |bridge: &mut Bridge,
                           editor: &Value,
                           operation_id: &str,
                           before: &str| {
            bridge.call("desktop_act_batch", json!({
                "operation_id":operation_id, "steps":[{"action":"type_text","target":{"ref":editor["ref"]},
                "text":draft,"before":{"value_equals":before},"expect":{"value_equals":draft}}]
            }))
        };
        let refused = write_draft(
            &mut bridge,
            &editor,
            "fixture-draft-mismatch",
            "不是当前草稿",
        );
        assert_eq!(refused["ok"], false, "{refused}");
        assert_eq!(refused["phase"], "failed", "{refused}");
        assert_eq!(refused["code"], "stale_ref", "{refused}");
        assert_eq!(refused["effect"], "none", "{refused}");
        assert_eq!(refused["completed"], 0, "{refused}");
        assert_eq!(refused["stopped_at"], 1, "{refused}");
        assert_eq!(
            refused["evidence"]["check"], "before.value_equals",
            "{refused}"
        );
        assert_eq!(refused["evidence"]["matched"], false, "{refused}");
        assert_eq!(backend.editor.writes.load(Ordering::SeqCst), 0);
        assert!(backend.editor.buffer.lock().unwrap().is_empty());

        let refreshed = read_editor(&mut bridge);
        assert_eq!(refreshed["value_preview"], "");
        let written = write_draft(&mut bridge, &refreshed, "fixture-draft", "");
        assert_eq!(written["ok"], true, "{written}");
        assert_eq!(written["phase"], "succeeded", "{written}");
        assert_eq!(written["effect"], "confirmed", "{written}");
        assert_eq!(written["completed"], 1, "{written}");
        assert_eq!(written["evidence"]["check"], "value_equals", "{written}");
        assert_eq!(written["evidence"]["matched"], true, "{written}");
        assert_eq!(read_editor(&mut bridge)["value_preview"], draft);
        assert_eq!(backend.editor.writes.load(Ordering::SeqCst), 1);
        assert_eq!(backend.editor.buffer.lock().unwrap().as_str(), draft);

        let released = bridge.call("desktop_control", json!({"action":"release"}));
        assert_eq!(released["ok"], true, "{released}");
        assert_eq!(released["action"], "release", "{released}");
        assert_eq!(released["state"], "idle", "{released}");
        let status = bridge.call("desktop_status", json!({}));
        assert_eq!(status["ok"], true, "{status}");
        assert_eq!(status["online"], true, "{status}");
        assert!(status.get("owner").is_none(), "{status}");
        bridge
    });
}
