//! The real program, started from its environment.

use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    process::{Child, Command, Stdio},
    sync::Mutex,
    time::{Duration, Instant},
};

use ed25519_dalek::SigningKey;
use serde_json::Value;
use tamma_brain_core::util::b64e;

struct Server(Child, SocketAddr);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn key(n: u8) -> String {
    b64e(&[n; 32])
}

fn spawn(env: &[(&str, &str)]) -> Server {
    let free = TcpListener::bind("127.0.0.1:0").expect("port");
    let addr = free.local_addr().expect("addr");
    drop(free);
    let public = SigningKey::from_bytes(&[1; 32]).verifying_key();
    let mut c = Command::new(env!("CARGO_BIN_EXE_tamma-brain-server"));
    c.env_clear()
        .env("TAMMA_BRAIN_ADDR", addr.to_string())
        .env(
            "TAMMA_BRAIN_SEAT_PUBKEYS",
            format!("k:{}", b64e(public.as_bytes())),
        )
        .env("TAMMA_BRAIN_TOKEN_KEYS", format!("1:{}", key(2)))
        .env("TAMMA_BRAIN_TOKEN_ACTIVE_KID", "1")
        .env("TAMMA_BRAIN_WATERMARK_KEY", key(3))
        .envs(env.iter().copied())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    Server(c.spawn().expect("spawn"), addr)
}

/// `GET /version`, or `None` when the program stopped instead of serving.
fn version(env: &[(&str, &str)]) -> Option<Value> {
    // One at a time, so that no two pick the same free port.
    static ONE: Mutex<()> = Mutex::new(());
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let mut s = spawn(env);
    let until = Instant::now() + Duration::from_secs(30);
    while Instant::now() < until {
        if let Some(status) = s.0.try_wait().expect("wait") {
            assert!(!status.success());
            return None;
        }
        if let Ok(mut t) = TcpStream::connect(s.1) {
            t.set_read_timeout(Some(Duration::from_secs(5)))
                .expect("timeout");
            t.write_all(b"GET /version HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
                .expect("write");
            let mut text = String::new();
            t.read_to_string(&mut text).expect("read");
            let body = text.split_once("\r\n\r\n").expect("body").1;
            return Some(serde_json::from_str(body).expect("json"));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("the server neither served nor stopped");
}

#[test]
fn it_serves_elsa_cells_and_nothing_else() {
    let cell_key = key(4);
    let cells = [("TAMMA_BRAIN_CELL_KEY_DESKTOP", cell_key.as_str())];
    let v = version(&cells).expect("serves");
    assert_eq!(v["backend"], "elsa_cells");
    // Deployments that still name the backend keep working.
    let named = [cells[0], ("TAMMA_BRAIN_BACKEND", "elsa_cells")];
    assert!(version(&named).is_some());
    let gone = [cells[0], ("TAMMA_BRAIN_BACKEND", "pack")];
    assert_eq!(version(&gone), None);
    // A gateway that could reach no cell does not start.
    assert_eq!(version(&[]), None);
}

#[test]
fn min_desktop_version_setting_rejects_bad_values_and_allows_empty_or_xyz() {
    let cell_key = key(4);
    let base = ("TAMMA_BRAIN_CELL_KEY_DESKTOP", cell_key.as_str());

    // Empty = off (starts).
    assert!(version(&[base, ("TAMMA_BRAIN_MIN_DESKTOP_VERSION", "")]).is_some());
    // Valid x.y.z (starts).
    assert!(version(&[base, ("TAMMA_BRAIN_MIN_DESKTOP_VERSION", "0.1.69")]).is_some());

    // Non-x.y.z values fail at startup.
    for var in [
        "TAMMA_BRAIN_MIN_DESKTOP_VERSION",
        "TAMMA_BRAIN_MIN_DESKTOP_VERSION_START",
        "TAMMA_BRAIN_DESKTOP_PAUSE_VERSION",
    ] {
        // Empty = off (starts).
        assert!(
            version(&[base, (var, "")]).is_some(),
            "expected startup success for empty {var}"
        );
        // Valid x.y.z (starts), including the 9-digit maximum per part.
        for ok in ["0.1.78", "999999999.999999999.999999999"] {
            assert!(
                version(&[base, (var, ok)]).is_some(),
                "expected startup success for valid {var}=`{ok}`"
            );
        }
        for bad in [
            "not-a-version",
            "0.1",
            "0.1.69.1",
            "0.1.69-dev",
            "0.1.69+build",
            "v0.1.69",
            "01.2.3",
            "1000000000.0.0",
            "18446744073709551616.1.0",
        ] {
            assert_eq!(
                version(&[base, (var, bad)]),
                None,
                "expected startup failure for {var}=`{bad}`"
            );
        }
    }
}
