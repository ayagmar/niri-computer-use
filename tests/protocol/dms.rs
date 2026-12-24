//! A fake DMS, the Dank Material Shell: the instance files `dms run` writes for the fixture's display,
//! naming this test's process as the shell, and Quickshell's IPC socket answering
//! `lock status` with a reply the test sets. Each reply passes the fixture's hold point
//! `dms:lock`.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{UnixListener, UnixStream};

use crate::fixture::{DISPLAY, Fixture};
use crate::holds::Points;

/// `lock status` as Quickshell frames the call: the `StringCallCommand` variant, the
/// target and function as UTF-16BE strings with their byte lengths, and no arguments.
const REQUEST: [u8; 33] = [
    0x03, 0x00, 0x00, 0x00, 0x08, 0x00, 0x6c, 0x00, 0x6f, 0x00, 0x63, 0x00, 0x6b, 0x00, 0x00, 0x00,
    0x0c, 0x00, 0x73, 0x00, 0x74, 0x00, 0x61, 0x00, 0x74, 0x00, 0x75, 0x00, 0x73, 0x00, 0x00, 0x00,
    0x00,
];

/// The status the fake shell returns, and how late; the test changes both.
#[derive(Debug, Clone)]
pub(crate) struct Shell(Arc<Mutex<(&'static str, Duration)>>);

impl Shell {
    pub(crate) fn set(&self, status: &'static str) {
        self.0.lock().unwrap().0 = status;
    }

    /// Answers every call `delay` later.
    pub(crate) fn delay(&self, delay: Duration) {
        self.0.lock().unwrap().1 = delay;
    }
}

/// Writes the instance files and answers every connection, each in a task of its own.
pub(crate) fn start(fixture: &Fixture, status: &'static str) -> Shell {
    let listener = listen(fixture);
    let current = Shell(Arc::new(Mutex::new((status, Duration::ZERO))));
    let state = current.clone();
    let points = fixture.points();
    tokio::spawn(async move {
        while let Ok((connection, _)) = listener.accept().await {
            tokio::spawn(serve(connection, state.clone(), points.clone()));
        }
    });
    current
}

/// The shell on another display has reused a PID in this display's stale files.
pub(crate) fn start_with_reused_pid(fixture: &Fixture) {
    let _shell = start(fixture, UNLOCKED);
    let run = fixture.dir.join("run");
    std::fs::write(run.join("dms-1.session"), "wayland-other").unwrap();
    std::fs::write(run.join("dms-2.session"), DISPLAY).unwrap();
    std::fs::write(run.join("dms-2.pid"), std::process::id().to_string()).unwrap();
}

/// Writes the instance files and takes every connection, but never answers, as a shell
/// whose QML thread is stuck does: the kernel accepts the connection all the same.
pub(crate) fn start_silent(fixture: &Fixture) {
    let listener = listen(fixture);
    tokio::spawn(async move {
        while let Ok((connection, _)) = listener.accept().await {
            tokio::spawn(async move {
                let _held = connection;
                std::future::pending::<()>().await;
            });
        }
    });
}

/// The instance files `dms run` writes for the fixture's display, naming this test's
/// process as the shell, and the shell's socket.
fn listen(fixture: &Fixture) -> UnixListener {
    let shell = std::process::id();
    let run = fixture.dir.join("run");
    std::fs::write(run.join("dms-1.session"), DISPLAY).unwrap();
    std::fs::write(run.join("dms-1.pid"), shell.to_string()).unwrap();
    let process = std::fs::read_to_string("/proc/self/stat").unwrap();
    // Field 22, counting from the state after the parenthesized command name.
    let (_, fields) = process.rsplit_once(") ").unwrap();
    let start = fields.split_whitespace().nth(19).unwrap();
    std::fs::write(run.join("dms-1.start"), format!("1 {start}")).unwrap();
    let socket = run.join(format!("quickshell/by-pid/{shell}/ipc.sock"));
    std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
    UnixListener::bind(socket).unwrap()
}

async fn serve(mut connection: UnixStream, state: Shell, points: Points) {
    let mut request = [0; REQUEST.len()];
    if connection.read_exact(&mut request).await.is_err() {
        return;
    }
    assert_eq!(request, REQUEST);
    let _busy = points.pass("dms:lock".to_owned()).await;
    let (status, delay) = *state.0.lock().unwrap();
    tokio::time::sleep(delay).await;
    let units: Vec<u16> = status.encode_utf16().collect();
    // `Completed`, not void, then the returned string.
    let mut reply = vec![5, 0];
    reply.extend(u32::try_from(units.len() * 2).unwrap().to_be_bytes());
    reply.extend(units.iter().flat_map(|unit| unit.to_be_bytes()));
    // The server may have given up on a held reply.
    connection.write_all(&reply).await.ok();
}

pub(crate) const UNLOCKED: &str = r#"{"shouldLock":false,"sessionLockLocked":false,"sessionLockSecure":false,"pendingLock":false,"customLocker":false,"customLockerSpawned":false,"loginctlLocked":false}"#;
pub(crate) const LOCKED: &str = r#"{"shouldLock":true,"sessionLockLocked":true,"sessionLockSecure":true,"pendingLock":false,"customLocker":false,"customLockerSpawned":false,"loginctlLocked":false}"#;
