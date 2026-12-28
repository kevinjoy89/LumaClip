//! 在线更新在常驻壳与异步宿主中的端到端离线接线测试

use lumaclip_application::capture_actor::{CaptureStorageActor, CaptureStorageCore};
use lumaclip_application::clipboard_worker::{ClipboardIoWorker, ClipboardPauseGate};
use lumaclip_application::fakes::{
    FakeAutoPaste, FakeCapabilities, FakeClipboard, FakeForeground, FakeHistory,
};
use lumaclip_application::settings::SettingsStore;
use lumaclip_application::update::{
    expected_checksum_asset_name, expected_update_asset_name, DownloadedUpdate,
    ReleaseCheckResponse, UpdateAssetInfo, UpdateCheckRequest, UpdateError, UpdateErrorCode,
    UpdatePort, UpdateReleaseInfo, UpdateState, UPDATE_LATEST_RELEASE_ENDPOINT, UPDATE_REPO,
};
use lumaclip_application::{
    ApplicationService, ClipboardObservation, ClipboardObservationPort, PortError, ThumbnailCache,
};
use lumaclip_gpui_shell::{
    AsyncResidentHost, GpuiResidentShell, Locale, SettingsAction, ShellProjection, TrayCommand,
    SETTINGS_ACTIONS,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);
const VALID_SHA256: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn temp_data_dir(label: &str) -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    let seq = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "lumaclip-update-wiring-{label}-{}-{nonce}-{seq}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("创建测试目录失败");
    dir
}

#[derive(Default)]
struct IdleObserver;

impl ClipboardObservationPort for IdleObserver {
    fn next_observation(&mut self) -> Result<Option<ClipboardObservation>, PortError> {
        Ok(None)
    }
}

#[derive(Default)]
struct Recorder {
    check_calls: usize,
    download_calls: usize,
    apply_calls: usize,
    cleanup_calls: usize,
    last_endpoint: Option<String>,
}

struct FakeUpdatePort {
    in_place_supported: bool,
    tag_name: String,
    actual_sha256: Result<String, UpdateError>,
    apply_result: Result<(), UpdateError>,
    recorder: Arc<Mutex<Recorder>>,
}

impl FakeUpdatePort {
    fn available(tag_name: &str) -> (Self, Arc<Mutex<Recorder>>) {
        let recorder = Arc::new(Mutex::new(Recorder::default()));
        let port = Self {
            in_place_supported: true,
            tag_name: tag_name.to_owned(),
            actual_sha256: Ok(VALID_SHA256.to_owned()),
            apply_result: Ok(()),
            recorder: Arc::clone(&recorder),
        };
        (port, recorder)
    }
}

impl UpdatePort for FakeUpdatePort {
    fn supports_in_place_update(&self) -> bool {
        self.in_place_supported
    }

    fn fetch_latest_release(
        &mut self,
        request: &UpdateCheckRequest,
    ) -> Result<ReleaseCheckResponse, UpdateError> {
        let mut recorder = self.recorder.lock().expect("recorder lock");
        recorder.check_calls += 1;
        recorder.last_endpoint = Some(request.endpoint.clone());
        let asset_name = expected_update_asset_name(&self.tag_name, &request.os, &request.arch)
            .expect("测试平台应受支持");
        let checksum_name = expected_checksum_asset_name(&asset_name);
        Ok(ReleaseCheckResponse {
            tag_name: self.tag_name.clone(),
            html_url: format!(
                "https://github.com/{UPDATE_REPO}/releases/tag/{}",
                self.tag_name
            ),
            assets: vec![
                UpdateAssetInfo {
                    name: asset_name.clone(),
                    download_url: format!(
                        "https://github.com/{UPDATE_REPO}/releases/download/{}/{asset_name}",
                        self.tag_name
                    ),
                    size_bytes: Some(4096),
                },
                UpdateAssetInfo {
                    name: checksum_name.clone(),
                    download_url: format!(
                        "https://objects.githubusercontent.com/lumaclip/{checksum_name}"
                    ),
                    size_bytes: Some(128),
                },
            ],
        })
    }

    fn download_release(
        &mut self,
        release: &UpdateReleaseInfo,
        on_progress: &mut dyn FnMut(u64, Option<u64>),
    ) -> Result<DownloadedUpdate, UpdateError> {
        self.recorder.lock().expect("recorder lock").download_calls += 1;
        on_progress(2048, Some(4096));
        on_progress(4096, Some(4096));
        Ok(DownloadedUpdate {
            archive_path: PathBuf::from("/tmp/lumaclip-fake-update.bin"),
            checksum_text: format!("{VALID_SHA256}  {}\n", release.asset.name),
        })
    }

    fn compute_sha256(&mut self, _archive_path: &Path) -> Result<String, UpdateError> {
        self.actual_sha256.clone()
    }

    fn cleanup_download(&mut self, _downloaded: &DownloadedUpdate) {
        self.recorder.lock().expect("recorder lock").cleanup_calls += 1;
    }

    fn apply_and_relaunch(
        &mut self,
        _release: &UpdateReleaseInfo,
        _downloaded: &DownloadedUpdate,
    ) -> Result<(), UpdateError> {
        self.recorder.lock().expect("recorder lock").apply_calls += 1;
        self.apply_result.clone()
    }
}

fn make_shell(data_dir: &Path, port: FakeUpdatePort) -> GpuiResidentShell {
    let service = ApplicationService::new(
        FakeHistory::default(),
        FakeClipboard::default(),
        FakeForeground::default(),
        FakeAutoPaste::default(),
        FakeCapabilities::available(),
    )
    .with_settings(SettingsStore::open_in_data_dir(data_dir));
    GpuiResidentShell::new(service).with_update_port(port)
}

#[test]
fn settings_actions_include_auto_check_and_check_for_updates() {
    assert!(SETTINGS_ACTIONS.contains(&SettingsAction::AutoCheckUpdates));
    assert!(SETTINGS_ACTIONS.contains(&SettingsAction::CheckForUpdates));
}

#[test]
fn shell_auto_check_defaults_off_and_persists_when_enabled() {
    let data_dir = temp_data_dir("auto-check");
    let (port, recorder) = FakeUpdatePort::available("v9.9.9");
    let mut shell = make_shell(&data_dir, port);

    assert!(!shell.view().auto_check_updates);
    shell.maybe_check_updates_on_startup();
    assert_eq!(recorder.lock().expect("recorder lock").check_calls, 0);
    assert_eq!(shell.update_state(), &UpdateState::Idle);

    assert!(shell
        .handle_tray(TrayCommand::SetAutoCheckUpdates { enabled: true })
        .is_empty());
    assert!(shell.view().auto_check_updates);
    drop(shell);

    let (port2, recorder2) = FakeUpdatePort::available("v9.9.9");
    let mut restarted = make_shell(&data_dir, port2);
    assert!(restarted.view().auto_check_updates);
    restarted.maybe_check_updates_on_startup();
    assert_eq!(recorder2.lock().expect("recorder lock").check_calls, 1);
    assert!(matches!(
        restarted.update_state(),
        UpdateState::Available(_)
    ));

    let _ = fs::remove_dir_all(data_dir);
}

#[test]
fn shell_manual_check_requires_explicit_download_and_apply() {
    let data_dir = temp_data_dir("manual-check");
    let (port, recorder) = FakeUpdatePort::available("v9.9.9");
    let mut shell = make_shell(&data_dir, port);

    shell.handle_tray(TrayCommand::CheckForUpdates);
    assert!(shell.view().settings_visible);
    assert!(matches!(
        shell.update_state(),
        UpdateState::Available(info) if info.version == "9.9.9"
    ));
    {
        let state = recorder.lock().expect("recorder lock");
        assert_eq!(state.check_calls, 1);
        assert_eq!(
            state.last_endpoint.as_deref(),
            Some(UPDATE_LATEST_RELEASE_ENDPOINT)
        );
        assert_eq!(state.download_calls, 0);
    }

    shell.handle_tray(TrayCommand::DownloadAndUpdate);
    assert!(matches!(
        shell.update_state(),
        UpdateState::Applying { version } if version == "9.9.9"
    ));
    assert!(!shell.view().running);
    let state = recorder.lock().expect("recorder lock");
    assert_eq!(state.download_calls, 1);
    assert_eq!(state.apply_calls, 1);

    let _ = fs::remove_dir_all(data_dir);
}

#[test]
fn shell_unsupported_install_and_failed_apply_surface_localized_feedback() {
    let data_dir = temp_data_dir("unsupported");
    let (mut port, recorder) = FakeUpdatePort::available("v9.9.9");
    port.in_place_supported = false;
    let mut shell = make_shell(&data_dir, port);
    shell.handle_tray(TrayCommand::SetLocale(Locale::EnUs));

    shell.handle_tray(TrayCommand::CheckForUpdates);
    assert!(shell
        .ui_state()
        .status_message
        .as_deref()
        .unwrap_or_default()
        .contains("In-place update is unsupported"));

    shell.handle_tray(TrayCommand::DownloadAndUpdate);
    assert!(matches!(
        shell.update_state(),
        UpdateState::Failed {
            code: UpdateErrorCode::UnsupportedInstall,
            release_url: Some(_),
        }
    ));
    assert_eq!(recorder.lock().expect("recorder lock").download_calls, 0);

    let fail_data_dir = temp_data_dir("apply-failed");
    let (mut fail_port, fail_recorder) = FakeUpdatePort::available("v9.9.9");
    fail_port.apply_result = Err(UpdateError::new(UpdateErrorCode::ApplyFailed));
    let mut fail_shell = make_shell(&fail_data_dir, fail_port);
    fail_shell.handle_tray(TrayCommand::CheckForUpdates);
    fail_shell.handle_tray(TrayCommand::DownloadAndUpdate);
    assert!(matches!(
        fail_shell.update_state(),
        UpdateState::Failed {
            code: UpdateErrorCode::ApplyFailed,
            release_url: Some(_),
        }
    ));
    assert!(fail_shell.view().running);
    assert_eq!(
        fail_recorder.lock().expect("recorder lock").cleanup_calls,
        1
    );
    assert!(fail_shell
        .ui_state()
        .status_message
        .as_deref()
        .unwrap_or_default()
        .contains("已回滚并保留当前版本"));

    let _ = fs::remove_dir_all(data_dir);
    let _ = fs::remove_dir_all(fail_data_dir);
}

fn wait_for_update_state(
    host: &mut AsyncResidentHost,
    predicate: impl Fn(&UpdateState) -> bool,
) -> Vec<UpdateState> {
    let mut seen = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        host.dispatch_pending();
        let current = host.update_state().clone();
        if seen.last() != Some(&current) {
            seen.push(current.clone());
        }
        if predicate(&current) {
            return seen;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for update state; last={current:?}, seen={seen:?}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

struct BlockingUpdatePort {
    gate: Arc<(Mutex<bool>, Condvar)>,
    inner: FakeUpdatePort,
}

impl UpdatePort for BlockingUpdatePort {
    fn supports_in_place_update(&self) -> bool {
        self.inner.supports_in_place_update()
    }

    fn fetch_latest_release(
        &mut self,
        request: &UpdateCheckRequest,
    ) -> Result<ReleaseCheckResponse, UpdateError> {
        let (lock, cvar) = &*self.gate;
        let released = lock.lock().expect("gate lock");
        let (released, timeout) = cvar
            .wait_timeout_while(released, Duration::from_millis(500), |open| !*open)
            .expect("gate wait");
        if timeout.timed_out() && !*released {
            return Err(UpdateError::new(UpdateErrorCode::NetworkFailed));
        }
        drop(released);
        self.inner.fetch_latest_release(request)
    }

    fn download_release(
        &mut self,
        release: &UpdateReleaseInfo,
        on_progress: &mut dyn FnMut(u64, Option<u64>),
    ) -> Result<DownloadedUpdate, UpdateError> {
        self.inner.download_release(release, on_progress)
    }

    fn compute_sha256(&mut self, archive_path: &Path) -> Result<String, UpdateError> {
        self.inner.compute_sha256(archive_path)
    }

    fn cleanup_download(&mut self, downloaded: &DownloadedUpdate) {
        self.inner.cleanup_download(downloaded);
    }

    fn apply_and_relaunch(
        &mut self,
        release: &UpdateReleaseInfo,
        downloaded: &DownloadedUpdate,
    ) -> Result<(), UpdateError> {
        self.inner.apply_and_relaunch(release, downloaded)
    }
}

#[test]
fn async_host_dispatches_update_commands_and_startup_opt_in() {
    let data_dir = temp_data_dir("async-host");
    let store = SettingsStore::open_in_data_dir(&data_dir);
    let initial_settings = store.load().settings;
    let actor =
        CaptureStorageActor::spawn_with(|| Ok(CaptureStorageCore::new(FakeHistory::default())))
            .expect("spawn actor");
    let pause_gate = ClipboardPauseGate::new();
    let worker = ClipboardIoWorker::spawn(IdleObserver, FakeClipboard::default(), pause_gate)
        .expect("spawn clipboard worker");
    let (port, recorder) = FakeUpdatePort::available("v9.9.9");
    let projection = ShellProjection::from_settings(
        &initial_settings,
        FakeCapabilities::available().state,
        None,
    );
    let mut host = AsyncResidentHost::new(
        actor,
        worker,
        None,
        Box::new(FakeForeground::default()),
        ThumbnailCache::new(),
        projection,
    )
    .with_settings_store(store.clone(), initial_settings)
    .with_update_port(port);

    host.maybe_check_updates_on_startup();
    assert_eq!(recorder.lock().expect("recorder lock").check_calls, 0);

    host.dispatch_tray(TrayCommand::SetAutoCheckUpdates { enabled: true })
        .expect("persist auto_check_updates");
    assert!(store.load().settings.auto_check_updates);

    host.dispatch_tray(TrayCommand::CheckForUpdates)
        .expect("check for updates");
    wait_for_update_state(&mut host, |state| {
        matches!(state, UpdateState::Available(_))
    });
    assert_eq!(recorder.lock().expect("recorder lock").download_calls, 0);

    host.dispatch_tray(TrayCommand::DownloadAndUpdate)
        .expect("download and update");
    wait_for_update_state(&mut host, |state| {
        matches!(state, UpdateState::Applying { .. })
    });
    assert!(!host.projection().view().running);
    assert_eq!(recorder.lock().expect("recorder lock").apply_calls, 1);

    let _ = fs::remove_dir_all(data_dir);
}

#[test]
fn async_host_stays_running_when_update_apply_fails() {
    let data_dir = temp_data_dir("async-host-fail");
    let store = SettingsStore::open_in_data_dir(&data_dir);
    let initial_settings = store.load().settings;
    let actor =
        CaptureStorageActor::spawn_with(|| Ok(CaptureStorageCore::new(FakeHistory::default())))
            .expect("spawn actor");
    let pause_gate = ClipboardPauseGate::new();
    let worker = ClipboardIoWorker::spawn(IdleObserver, FakeClipboard::default(), pause_gate)
        .expect("spawn clipboard worker");
    let (mut port, recorder) = FakeUpdatePort::available("v9.9.9");
    port.apply_result = Err(UpdateError::new(UpdateErrorCode::PermissionDenied));
    let projection = ShellProjection::from_settings(
        &initial_settings,
        FakeCapabilities::available().state,
        None,
    );
    let mut host = AsyncResidentHost::new(
        actor,
        worker,
        None,
        Box::new(FakeForeground::default()),
        ThumbnailCache::new(),
        projection,
    )
    .with_settings_store(store, initial_settings)
    .with_update_port(port);

    host.dispatch_tray(TrayCommand::CheckForUpdates)
        .expect("check for updates");
    wait_for_update_state(&mut host, |state| {
        matches!(state, UpdateState::Available(_))
    });
    host.dispatch_tray(TrayCommand::DownloadAndUpdate)
        .expect("download and update failure should not error dispatch");
    wait_for_update_state(&mut host, |state| {
        matches!(state, UpdateState::Failed { .. })
    });
    assert!(matches!(
        host.update_state(),
        UpdateState::Failed {
            code: UpdateErrorCode::PermissionDenied,
            release_url: Some(_),
        }
    ));
    assert!(host.projection().view().running);
    assert_eq!(recorder.lock().expect("recorder lock").cleanup_calls, 1);

    let _ = fs::remove_dir_all(data_dir);
}

#[test]
fn async_host_runs_update_check_off_ui_thread_without_blocking() {
    let data_dir = temp_data_dir("async-host-nonblocking");
    let store = SettingsStore::open_in_data_dir(&data_dir);
    let initial_settings = store.load().settings;
    let actor =
        CaptureStorageActor::spawn_with(|| Ok(CaptureStorageCore::new(FakeHistory::default())))
            .expect("spawn actor");
    let pause_gate = ClipboardPauseGate::new();
    let worker = ClipboardIoWorker::spawn(IdleObserver, FakeClipboard::default(), pause_gate)
        .expect("spawn clipboard worker");
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let (inner, recorder) = FakeUpdatePort::available("v9.9.9");
    let blocking_port = BlockingUpdatePort {
        gate: Arc::clone(&gate),
        inner,
    };
    let projection = ShellProjection::from_settings(
        &initial_settings,
        FakeCapabilities::available().state,
        None,
    );
    let mut host = AsyncResidentHost::new(
        actor,
        worker,
        None,
        Box::new(FakeForeground::default()),
        ThumbnailCache::new(),
        projection,
    )
    .with_settings_store(store, initial_settings)
    .with_update_port(blocking_port);

    let started = Instant::now();
    host.dispatch_tray(TrayCommand::CheckForUpdates)
        .expect("dispatch check should not block");
    assert!(
        started.elapsed() < Duration::from_millis(200),
        "CheckForUpdates blocked the caller thread: {:?}",
        started.elapsed()
    );
    assert_eq!(host.update_state(), &UpdateState::Checking);
    assert_eq!(recorder.lock().expect("recorder lock").check_calls, 0);

    // 放行后台线程后，宿主通过 dispatch_pending 收敛至 Available
    {
        let (lock, cvar) = &*gate;
        *lock.lock().expect("gate lock") = true;
        cvar.notify_all();
    }
    wait_for_update_state(&mut host, |state| {
        matches!(state, UpdateState::Available(_))
    });
    assert_eq!(recorder.lock().expect("recorder lock").check_calls, 1);

    let _ = fs::remove_dir_all(data_dir);
}
