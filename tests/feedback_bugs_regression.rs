//! Regression tests for `kuku-core` covering `BUG-D15-02` (QEMU abnormal exit leaves VM stuck
//! in `Running` and leaks multi-instance admission slots).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use kuku_core::error::Result;
use kuku_core::integration::{RootMode, WindowMode};
use kuku_core::manager::{
    HostAdmissionPolicy, VmHandle, VmInstanceControl, VmLauncher, VmManager,
};
use kuku_core::vm::{GraphicsMode, ImageSelection, VmConfig, VmId, VmStatus};

struct ExitingVmControl {
    alive: Arc<AtomicBool>,
    shutdown_called: Arc<AtomicBool>,
}

impl VmInstanceControl for ExitingVmControl {
    fn send_touch(&mut self, _x: u32, _y: u32, _pressure: u16) -> Result<()> {
        Ok(())
    }
    fn is_alive(&mut self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }
    fn shutdown(&mut self) -> Result<()> {
        self.shutdown_called.store(true, Ordering::SeqCst);
        Ok(())
    }
}

struct MockLauncher {
    alive_by_id: Arc<Mutex<HashMap<VmId, Arc<AtomicBool>>>>,
    shutdown_by_id: Arc<Mutex<HashMap<VmId, Arc<AtomicBool>>>>,
}

impl VmLauncher for MockLauncher {
    fn launch(&self, config: &VmConfig) -> Result<VmHandle> {
        let alive = Arc::new(AtomicBool::new(true));
        let shutdown_called = Arc::new(AtomicBool::new(false));
        self.alive_by_id
            .lock()
            .unwrap()
            .insert(config.id.clone(), Arc::clone(&alive));
        self.shutdown_by_id
            .lock()
            .unwrap()
            .insert(config.id.clone(), Arc::clone(&shutdown_called));
        Ok(VmHandle::new(
            config.id.clone(),
            Some(5151),
            format!("/tmp/{}.qmp", config.id),
            Box::new(ExitingVmControl {
                alive,
                shutdown_called,
            }),
        ))
    }
}

#[test]
fn bug_d15_02_unexpected_qemu_exit_reaps_to_stopped_releases_admission_and_allows_restart() {
    let alive_by_id = Arc::new(Mutex::new(HashMap::new()));
    let shutdown_by_id = Arc::new(Mutex::new(HashMap::new()));
    let policy = HostAdmissionPolicy {
        max_hv_address_spaces: 1,
        max_total_memory_mb: 4096,
    };
    let mgr = VmManager::with_launcher_and_admission(
        Box::new(MockLauncher {
            alive_by_id: Arc::clone(&alive_by_id),
            shutdown_by_id: Arc::clone(&shutdown_by_id),
        }),
        policy,
    );

    let cfg = VmConfig {
        id: VmId::from("qqmusic-crash-test"),
        name: "QQMusicCrashTest".into(),
        cores: 4,
        memory_mb: 4096,
        resolution: (1920, 1080),
        refresh_rate: 120,
        image: ImageSelection::PureAosp { android_api: 35 },
        graphics: GraphicsMode::KosmicKrisp,
        root_enabled: false,
        stable_serial: None,
        window_mode: WindowMode::Auto,
        push_dex_readonly: true,
        root_mode: RootMode::SuOnly,
    };
    let id = mgr.create(cfg).unwrap();

    mgr.start(&id).unwrap();
    assert_eq!(mgr.status(&id), Some(VmStatus::Running));
    assert_eq!(mgr.admission_snapshot().active_vms, 1);
    assert_eq!(mgr.admission_snapshot().allocated_memory_mb, 4096);

    // Simulate QEMU child dying unexpectedly (e.g. SIGSEGV).
    alive_by_id
        .lock()
        .unwrap()
        .get(&id)
        .unwrap()
        .store(false, Ordering::SeqCst);

    let reaped = mgr.reap_exited_instances();
    assert_eq!(reaped, vec![id.clone()]);
    assert!(
        shutdown_by_id
            .lock()
            .unwrap()
            .get(&id)
            .unwrap()
            .load(Ordering::SeqCst),
        "BUG-D15-02 regression: reaping exited QEMU must run shutdown cleanup"
    );
    assert_eq!(
        mgr.status(&id),
        Some(VmStatus::Stopped),
        "BUG-D15-02 regression: exited QEMU must transition to Stopped, never remain Running"
    );
    assert_eq!(mgr.admission_snapshot().active_vms, 0);
    assert_eq!(mgr.admission_snapshot().allocated_memory_mb, 0);

    // Instance must restart cleanly immediately after being reaped.
    mgr.start(&id)
        .expect("BUG-D15-02 regression: reaped instance must restart cleanly");
    assert_eq!(mgr.status(&id), Some(VmStatus::Running));
    mgr.stop(&id).unwrap();
}
