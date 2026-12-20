//! The real program, started from its environment: which packs each backend
//! needs.

use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    path::Path,
    process::{Child, Command, Stdio},
    sync::Mutex,
    time::{Duration, Instant},
};

use ed25519_dalek::SigningKey;
use serde_json::Value;
use tamma_brain_core::{
    pack::{sign_bundle, MANIFEST_FILE, REFERENCE_PACK_JSON, SIGNATURE_FILE},
    util::{b64d, b64e},
};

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
fn elsa_cells_need_no_packs() {
    let cell_key = key(4);
    let elsa = [
        ("TAMMA_BRAIN_BACKEND", "elsa_cells"),
        ("TAMMA_BRAIN_CELL_KEY_DESKTOP", cell_key.as_str()),
    ];
    let v = version(&elsa).expect("serves");
    assert_eq!(v["backend"], "elsa_cells");
    assert_eq!(v["pack"], Value::Null);
    // A pack folder is ignored, even one that is not there.
    let mut with_dir = elsa.to_vec();
    with_dir.push(("TAMMA_BRAIN_PACK_DIR", "/nonexistent"));
    assert_eq!(version(&with_dir).expect("serves")["pack"], Value::Null);
}

#[test]
fn the_pack_backend_needs_a_signed_folder_outside_dev_mode() {
    assert_eq!(version(&[]), None);
    let missing = [("TAMMA_BRAIN_PACK_DIR", "/nonexistent")];
    assert_eq!(version(&missing), None);

    let dir = tempfile::tempdir().expect("dir");
    let signer = SigningKey::from_bytes(&[5; 32]);
    write_bundle(dir.path(), &signer);
    let path = dir.path().to_str().expect("path");
    let public = b64e(signer.verifying_key().as_bytes());
    let signed = [
        ("TAMMA_BRAIN_PACK_DIR", path),
        ("TAMMA_BRAIN_PACK_PUBKEYS", public.as_str()),
    ];
    assert_eq!(version(&signed).expect("serves")["pack"], "reference@1.1.1");
    // Signed by a key it does not trust.
    let other = b64e(SigningKey::from_bytes(&[6; 32]).verifying_key().as_bytes());
    let untrusted = [
        ("TAMMA_BRAIN_PACK_DIR", path),
        ("TAMMA_BRAIN_PACK_PUBKEYS", other.as_str()),
    ];
    assert_eq!(version(&untrusted), None);
}

#[test]
fn dev_mode_has_a_pack_without_a_folder() {
    let v = version(&[("TAMMA_BRAIN_DEV_MODE", "1")]).expect("serves");
    assert_eq!(v["pack"], "reference@1.1.1");
}

fn write_bundle(dir: &Path, signer: &SigningKey) {
    let files = [(
        "pack.json".to_string(),
        REFERENCE_PACK_JSON.as_bytes().to_vec(),
    )];
    let b = sign_bundle(signer, "pack.json", &files).expect("bundle");
    let write = |name: &str, bytes: &[u8]| std::fs::write(dir.join(name), bytes).expect("write");
    write(MANIFEST_FILE, &b64d(&b.manifest).expect("manifest"));
    write(SIGNATURE_FILE, b.signature.as_bytes());
    write("pack.json", REFERENCE_PACK_JSON.as_bytes());
}
