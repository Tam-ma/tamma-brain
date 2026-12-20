//! A local Lite gateway: the real Worker in workerd, on this computer only.
//!
//! Only two wrangler commands are ever run, both with `--local`: put an object
//! in the local R2, and `dev`. Every key is made for the run and thrown away,
//! and Cloudflare credentials are taken out of the environment, so nothing
//! here can reach an account.

use std::{
    fs,
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use ed25519_dalek::SigningKey;
use rand::rngs::OsRng;
use serde_json::{json, Value};
use tamma_brain_core::{
    auth::{client, key_thumbprint, Confirmation, SeatClaims},
    now_ms,
    pack::sign_bundle,
    util::b64e,
};
use tamma_brain_lite::channel::{bundle_digest, bundle_key, channel_key, sign_channel, Channel};
use tamma_brain_protocol::{CellPool, SeatTier, DPOP_HEADER};

/// Run with `npx`, at the version the deploy uses.
pub const WRANGLER: &str = "npx --yes wrangler@4.169.1";
const BUCKET: &str = "tamma-brain-lite-local";
const CHANNEL: &str = "lite";
const ISSUER: &str = "local";
const START_TIMEOUT: Duration = Duration::from_secs(90);

/// Where requests go: path, headers and body in, status and body out.
pub trait Gateway {
    fn post(
        &self,
        path: &str,
        headers: &[(String, String)],
        body: &[u8],
    ) -> Result<(u16, Value), String>;
}

/// The keys of one run. Never written anywhere but the run's own directory.
pub struct Keys {
    pub seat: SigningKey,
    pub pack: SigningKey,
    token: [u8; 32],
    watermark: [u8; 32],
}

impl Keys {
    pub fn generate() -> Self {
        Self {
            seat: SigningKey::generate(&mut OsRng),
            pack: SigningKey::generate(&mut OsRng),
            token: rand::random(),
            watermark: rand::random(),
        }
    }

    /// The Worker's vars and secrets, for a run as engine `engine_cap`.
    pub fn vars(&self, engine_cap: Option<u32>) -> Value {
        let mut v = json!({
            "CHANNEL": CHANNEL,
            "MIN_CHANNEL_SEQ": "1",
            "SEAT_ISSUER": ISSUER,
            "SEAT_AUDIENCE": ISSUER,
            "SEAT_PUBKEYS": format!("local:{}", b64e(self.seat.verifying_key().as_bytes())),
            "PACK_PUBKEYS": b64e(self.pack.verifying_key().as_bytes()),
            "TOKEN_KEYS": format!("200:{}", b64e(&self.token)),
            "TOKEN_ACTIVE_KID": "200",
            "WATERMARK_KEY": b64e(&self.watermark),
            // Nobody holds the matching token.
            "ADMIN_TOKEN_SHA256": hex::encode(rand::random::<[u8; 32]>()),
            // No one else uses this gateway.
            "RATE_PER_SECOND": "10000",
            "RATE_BURST": "10000",
        });
        if let Some(n) = engine_cap {
            v["ENGINE_CAP"] = n.to_string().into();
        }
        v
    }

    /// The R2 objects that make `pack_json` the active pack `tag`.
    pub fn objects(&self, tag: &str, pack_json: &str) -> Result<Vec<(String, Vec<u8>)>, String> {
        let err = |e: tamma_brain_core::CoreError| e.to_string();
        let files = [("pack.json".to_string(), pack_json.as_bytes().to_vec())];
        let bundle = sign_bundle(&self.pack, "pack.json", &files).map_err(err)?;
        let bundle = serde_json::to_vec(&bundle).map_err(|e| e.to_string())?;
        let channel = Channel {
            format: 1,
            channel: CHANNEL.into(),
            seq: 1,
            active: tag.into(),
            draining: vec![],
            retired: vec![],
            bundles: [(tag.to_string(), bundle_digest(&bundle))].into(),
        };
        let channel = sign_channel(&self.pack, &channel).map_err(err)?;
        let channel = serde_json::to_vec(&channel).map_err(|e| e.to_string())?;
        Ok(vec![
            (bundle_key(tag).map_err(err)?, bundle),
            (channel_key(CHANNEL).map_err(err)?, channel),
        ])
    }
}

/// A signed-in seat with one registered device.
pub struct Seat<'a> {
    gateway: &'a dyn Gateway,
    issuer: &'a SigningKey,
    device: SigningKey,
    bearer: String,
    minted_ms: u64,
}

const DEVICE: &str = "local-device";
const BEARER_MS: u64 = 900_000;

impl<'a> Seat<'a> {
    pub fn register(gateway: &'a dyn Gateway, issuer: &'a SigningKey) -> Result<Self, String> {
        let mut s = Self {
            gateway,
            issuer,
            device: SigningKey::generate(&mut OsRng),
            bearer: String::new(),
            minted_ms: 0,
        };
        let key = b64e(s.device.verifying_key().as_bytes());
        let body = json!({"device_id": DEVICE, "public_key": key});
        match s.post("/v1/devices/register", &body)? {
            (200..=299, _) => Ok(s),
            (status, v) => Err(format!(
                "the local gateway refused its seat ({status}): {v}"
            )),
        }
    }

    pub fn post(&mut self, path: &str, body: &Value) -> Result<(u16, Value), String> {
        let now = now_ms();
        // A run paused at a breakpoint can outlive its sign-in.
        if now.saturating_sub(self.minted_ms) > BEARER_MS / 2 {
            self.minted_ms = now;
            let claims = SeatClaims {
                iss: ISSUER.into(),
                aud: ISSUER.into(),
                sub: "local-seat".into(),
                tid: "local".into(),
                exp: (now + BEARER_MS) / 1000,
                iat: now / 1000,
                nbf: None,
                seat_tier: SeatTier::Free,
                tamma_ai_enabled: true,
                cnf: Some(Confirmation {
                    jkt: key_thumbprint(&self.device.verifying_key()),
                }),
                surface: CellPool::Desktop,
                test_seat: false,
            };
            self.bearer = client::mint_seat_jwt(self.issuer, "local", &claims);
        }
        let proof = client::dpop_proof(&self.device, DEVICE, "POST", path, &self.bearer, now);
        let headers = [
            ("authorization".into(), format!("Bearer {}", self.bearer)),
            ("content-type".into(), "application/json".into()),
            (DPOP_HEADER.to_string(), proof),
        ];
        let body = serde_json::to_vec(body).map_err(|e| e.to_string())?;
        self.gateway.post(path, &headers, &body)
    }
}

/// The Worker in workerd. Dropping it, or this process ending in any way,
/// stops it and deletes its directory.
pub struct Workerd {
    child: Child,
    dir: PathBuf,
    base: String,
    http: reqwest::blocking::Client,
}

/// Runs wrangler in its own process group until stdin closes, which happens
/// when the runner ends, however it ends.
const SUPERVISOR: &str = r#"dir=$1; shift
"$@" </dev/null >"$dir/wrangler.log" 2>&1 &
pid=$!
trap '' TERM
while read -r _; do :; done
kill -TERM -$$ 2>/dev/null
(sleep 5; rm -rf "$dir"; kill -KILL -$$) &
wait "$pid"
rm -rf "$dir"
kill -KILL -$$"#;

/// `wrangler` with no way to an account.
fn offline(cmd: &mut Command, dir: &Path) {
    for (k, _) in std::env::vars_os() {
        let name = k.to_string_lossy().to_uppercase();
        if name.starts_with("CLOUDFLARE_") || name.starts_with("CF_") {
            cmd.env_remove(&k);
        }
    }
    cmd.current_dir(dir)
        .env("CI", "1")
        .env("NO_COLOR", "1")
        .env("WRANGLER_SEND_METRICS", "false")
        .env("WRANGLER_HIDE_BANNER", "true")
        .env("WRANGLER_LOG_PATH", dir.join("logs"))
        .env("XDG_CONFIG_HOME", dir.join("config"));
}

impl Workerd {
    /// `worker` is the built Worker (`worker-build --release`).
    pub fn start(
        worker: &Path,
        wrangler: &str,
        vars: &Value,
        objects: &[(String, Vec<u8>)],
    ) -> Result<Self, String> {
        let io = |e: std::io::Error| format!("local gateway: {e}");
        let main = worker.join("index.js");
        let main = main.canonicalize().map_err(|_| {
            format!(
                "{} not found; build the Worker first: (cd crates/tamma-brain-lite-worker && worker-build --release)",
                main.display()
            )
        })?;
        let words: Vec<&str> = wrangler.split_whitespace().collect();
        let (program, first) = words.split_first().ok_or("--wrangler is empty")?;
        let tmp = tempfile::Builder::new()
            .prefix("tamma-flow-runner-")
            .tempdir()
            .map_err(io)?;
        let dir: PathBuf = tmp.path().canonicalize().map_err(io)?;
        let config = json!({
            "name": "tamma-brain-lite-local",
            "main": main,
            "compatibility_date": "2026-11-01",
            "workers_dev": false,
            "durable_objects": {"bindings": [{"name": "SEATS", "class_name": "SeatObject"}]},
            "migrations": [{"tag": "v1", "new_sqlite_classes": ["SeatObject"]}],
            "r2_buckets": [{"binding": "PACKS", "bucket_name": BUCKET}],
            "vars": vars,
        });
        fs::write(dir.join("wrangler.json"), config.to_string()).map_err(io)?;
        let common = [
            "--local",
            "--persist-to",
            "state",
            "--config",
            "wrangler.json",
        ];

        // One at a time: two wranglers cannot open the same local R2.
        for (i, (key, bytes)) in objects.iter().enumerate() {
            let file = format!("object-{i}");
            fs::write(dir.join(&file), bytes).map_err(io)?;
            let mut c = Command::new(program);
            offline(&mut c, &dir);
            let out = c
                .args(first)
                .args(["r2", "object", "put", &format!("{BUCKET}/{key}")])
                .args(["--file", &file])
                .args(common)
                .stdin(Stdio::null())
                .output()
                .map_err(|e| format!("{program}: {e}"))?;
            if !out.status.success() {
                let text = [out.stdout, out.stderr].concat();
                let text = String::from_utf8_lossy(&text);
                return Err(format!("could not store the pack locally:\n{text}"));
            }
        }

        let port = TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .map_err(io)?
            .port()
            .to_string();
        let mut c = Command::new("sh");
        offline(&mut c, &dir);
        c.args(["-c", SUPERVISOR, "sh"])
            .arg(&dir)
            .arg(program)
            .args(first)
            .args(["dev", "--ip", "127.0.0.1", "--port", &port])
            .args(common)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            c.process_group(0);
        }
        let child = c.spawn().map_err(io)?;
        // The supervisor deletes the directory from here on.
        let _ = tmp.keep();
        let gateway = Self {
            child,
            dir,
            base: format!("http://127.0.0.1:{port}"),
            http: reqwest::blocking::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(30))
                .build()
                .map_err(|e| e.to_string())?,
        };
        gateway.wait_ready()?;
        Ok(gateway)
    }

    /// The end of what the Worker and wrangler wrote.
    pub fn log(&self) -> String {
        // What the Worker logged takes a moment to arrive.
        std::thread::sleep(Duration::from_millis(500));
        let text = fs::read(self.dir.join("wrangler.log")).unwrap_or_default();
        let text = String::from_utf8_lossy(&text);
        let lines: Vec<&str> = text.lines().collect();
        lines[lines.len().saturating_sub(40)..].join("\n")
    }

    fn wait_ready(&self) -> Result<(), String> {
        let until = Instant::now() + START_TIMEOUT;
        loop {
            let url = format!("{}/healthz", self.base);
            if self.http.get(url).send().is_ok_and(|r| r.status() == 200) {
                return Ok(());
            }
            if Instant::now() > until {
                return Err(format!("the local gateway did not start:\n{}", self.log()));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

impl Gateway for Workerd {
    fn post(
        &self,
        path: &str,
        headers: &[(String, String)],
        body: &[u8],
    ) -> Result<(u16, Value), String> {
        let mut r = self.http.post(format!("{}{path}", self.base));
        for (k, v) in headers {
            r = r.header(k, v);
        }
        let r = r
            .body(body.to_vec())
            .send()
            .map_err(|e| format!("local gateway: {e}"))?;
        let status = r.status().as_u16();
        let bytes = r.bytes().map_err(|e| format!("local gateway: {e}"))?;
        Ok((
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        ))
    }
}

impl Drop for Workerd {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let until = Instant::now() + Duration::from_secs(10);
        while matches!(self.child.try_wait(), Ok(None)) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
