//! Temp roots for tests here and in `dat remote`: a state.db with the real schema and a
//! scriptable fake `dat`.

use crate::Host;

/// Tests run one at a time: a fork inherits a script's write fd, so a parallel exec fails with ETXTBSY.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub struct TestHost {
    _serial: std::sync::MutexGuard<'static, ()>,
    pub dir: tempfile::TempDir,
    pub host: Host,
}

impl TestHost {
    pub fn new() -> TestHost {
        let serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("data")).unwrap();
        rusqlite::Connection::open(dir.path().join("data/state.db")).unwrap()
            .execute_batch(dat_core::schema::SCHEMA).unwrap();
        let host = Host::with_bin(dir.path().to_path_buf(), dir.path().join("fake-dat"));
        TestHost { _serial: serial, dir, host }
    }

    /// `dat` becomes a sh script running `script`; it gets `--root <root>` and then the args.
    pub fn fake_dat(&self, script: &str) {
        use std::os::unix::fs::PermissionsExt;
        let p = self.dir.path().join("fake-dat");
        std::fs::write(&p, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    pub fn sql(&self, sql: &str) {
        self.host.open().unwrap().execute_batch(sql).unwrap();
    }
}
