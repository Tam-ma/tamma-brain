//! A local Lite gateway: the real Worker in workerd, on this computer only.
//!
//! Only two wrangler commands are ever run, both with `--local`: put an object
//! in the local R2, and `dev`. Every key is made for the run and thrown away.
//! Wrangler gets an empty home directory and none of this process's other
//! environment, so it finds no account to use.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant, SystemTime},
};

use ed25519_dalek::SigningKey;
use rand::rngs::OsRng;
use serde_json::{json, Value};
use tamma_brain_core::{
    auth::{client, key_thumbprint, Confirmation, SeatClaims},
    now_ms,
    pack::sign_bundle,
    requires::GATEWAY_VERSION,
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
    /// Never shown, not even in an error.
    secrets: Vec<String>,
    base: String,
    http: reqwest::blocking::Client,
}

/// The vars that are secrets: given to the Worker as secrets, so wrangler does
/// not print them.
const SECRETS: &[&str] = &["TOKEN_KEYS", "WATERMARK_KEY", "ADMIN_TOKEN_SHA256"];

/// Runs wrangler in its own process group until stdin closes, which happens
/// when the runner ends, however it ends. It waits for a first line, which says
/// the files are there, and stores the objects one at a time: two wranglers
/// cannot open the same local R2. `stopped` appears if wrangler ends by itself.
const SUPERVISOR: &str = r#"umask 077
dir=$1; shift
read -r _ || { rm -rf "$dir"; exit; }
(
  (
    while read -r file target; do
      "$@" r2 object put "$target" --file "$file" \
        --local --persist-to state --config wrangler.json </dev/null || exit 1
    done <objects
    "$@" dev --ip 127.0.0.1 --port 0 --inspector-port 0 \
      --local --persist-to state --config wrangler.json </dev/null
  )
  : >stopped
) >wrangler.log 2>&1 &
pid=$!
trap '' TERM
while read -r _; do :; done
kill -TERM -$$ 2>/dev/null
(sleep 5; rm -rf "$dir"; kill -KILL -$$) &
wait "$pid"
rm -rf "$dir"
kill -KILL -$$"#;

/// What wrangler gets of this process's environment. Everything else is left
/// out, an account's credentials above all.
fn keeps(name: &str) -> bool {
    let n = name.to_ascii_uppercase();
    n.starts_with("NPM_CONFIG_")
        || n.starts_with("LC_")
        || matches!(
            n.as_str(),
            "PATH"
                | "TMPDIR"
                | "LANG"
                | "TERM"
                | "HTTP_PROXY"
                | "HTTPS_PROXY"
                | "NO_PROXY"
                | "NODE_EXTRA_CA_CERTS"
        )
}

/// `wrangler` with no way to an account: an empty home, where it finds no
/// sign-in. `npx` keeps its cache, so it can work offline.
fn offline(cmd: &mut Command, dir: &Path) {
    cmd.env_clear();
    cmd.envs(std::env::vars_os().filter(|(k, _)| keeps(&k.to_string_lossy())));
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        for (name, file) in [("CACHE", ".npm"), ("USERCONFIG", ".npmrc")] {
            let lower = format!("npm_config_{}", name.to_lowercase());
            let set = [&lower, &format!("NPM_CONFIG_{name}")]
                .iter()
                .any(|n| std::env::var_os(n).is_some());
            if !set {
                cmd.env(lower, home.join(file));
            }
        }
    }
    cmd.current_dir(dir)
        .env("HOME", dir.join("home"))
        .env("CI", "1")
        .env("NO_COLOR", "1")
        .env("WRANGLER_SEND_METRICS", "false")
        .env("WRANGLER_HIDE_BANNER", "true")
        .env("WRANGLER_LOG_PATH", dir.join("logs"));
}

/// Take every secret, and any start of one that is long enough to matter, out
/// of `text` (wrangler shortens what it prints).
fn redact(text: &str, secrets: &[String]) -> String {
    const START: usize = 8;
    let mut out = text.to_string();
    for s in secrets.iter().filter(|s| s.is_ascii() && s.len() >= START) {
        while let Some(i) = out.find(&s[..START]) {
            let same = out[i..].bytes().zip(s.bytes());
            let n = same.take_while(|(a, b)| a == b).count();
            out.replace_range(i..i + n, "[hidden]");
        }
    }
    out
}

/// A new file only this user can read.
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut o = fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o.open(path)?.write_all(bytes)
}

const BUILD_WORKER: &str =
    "build the Worker first: (cd crates/tamma-brain-lite-worker && worker-build --release)";

/// The built Worker's entry file, if it is a build of this runner's version
/// and, inside a checkout, not older than the source.
fn built_worker(worker: &Path) -> Result<PathBuf, String> {
    let main = worker.join("index.js");
    let found = main.canonicalize();
    let main = found.map_err(|_| format!("{} not found; {BUILD_WORKER}", main.display()))?;
    let about = fs::read(worker.join("package.json")).unwrap_or_default();
    let about: Value = serde_json::from_slice(&about).unwrap_or_default();
    let version = about["version"].as_str().unwrap_or("unknown");
    if version != GATEWAY_VERSION {
        return Err(format!(
            "the Worker in {} is version {version}, and this runner is {GATEWAY_VERSION}; {BUILD_WORKER}",
            worker.display()
        ));
    }
    let Some(home) = main.parent().and_then(Path::parent) else {
        return Ok(main);
    };
    let crates = home
        .parent()
        .filter(|_| home.join("wrangler.toml").exists());
    if let Some(crates) = crates {
        let built = modified(&main).unwrap_or(SystemTime::UNIX_EPOCH);
        for c in ["core", "protocol", "lite", "lite-worker"] {
            let dir = crates.join(format!("tamma-brain-{c}"));
            for part in ["Cargo.toml", "src", "packs"] {
                if newest(&dir.join(part)).is_some_and(|t| t > built) {
                    return Err(format!(
                        "the Worker in {} is older than its source (tamma-brain-{c}); {BUILD_WORKER}",
                        worker.display()
                    ));
                }
            }
        }
    }
    Ok(main)
}

fn modified(p: &Path) -> Option<SystemTime> {
    fs::metadata(p).ok()?.modified().ok()
}

/// When the file, or the newest file in the directory, was changed.
fn newest(p: &Path) -> Option<SystemTime> {
    if !p.is_dir() {
        return modified(p);
    }
    let files = fs::read_dir(p).ok()?.flatten();
    files.filter_map(|f| newest(&f.path())).max()
}

/// The address in wrangler's `Ready on http://127.0.0.1:<port>`.
fn ready_on(log: &str) -> Option<String> {
    const READY: &str = "Ready on http://127.0.0.1:";
    let (_, rest) = log.split_once(READY)?;
    // Until the line has ended, the port may not be whole.
    let port: u16 = rest.split_once('\n')?.0.trim().parse().ok()?;
    Some(format!("http://127.0.0.1:{port}"))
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
        let main = built_worker(worker)?;
        let words: Vec<&str> = wrangler.split_whitespace().collect();
        if words.is_empty() {
            return Err("--wrangler is empty".into());
        }
        let mut private = tempfile::Builder::new();
        private.prefix("tamma-flow-runner-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            private.permissions(fs::Permissions::from_mode(0o700));
        }
        let tmp = private.tempdir().map_err(io)?;
        let dir: PathBuf = tmp.path().canonicalize().map_err(io)?;

        // The supervisor comes first: from here on it cleans up.
        let mut c = Command::new("sh");
        offline(&mut c, &dir);
        c.args(["-c", SUPERVISOR, "sh"])
            .arg(&dir)
            .args(words)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            c.process_group(0);
        }
        let child = c.spawn().map_err(io)?;
        let _ = tmp.keep();
        let mut gateway = Self {
            child,
            dir,
            secrets: Vec::new(),
            base: String::new(),
            http: reqwest::blocking::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(30))
                .build()
                .map_err(|e| e.to_string())?,
        };
        gateway.prepare(&main, vars, objects).map_err(io)?;
        gateway.wait_ready()?;
        Ok(gateway)
    }

    /// Write what wrangler needs, then let the supervisor go on.
    fn prepare(
        &mut self,
        main: &Path,
        vars: &Value,
        objects: &[(String, Vec<u8>)],
    ) -> std::io::Result<()> {
        let mut plain = vars.clone();
        let mut secret = String::new();
        for name in SECRETS {
            let v = plain.as_object_mut().and_then(|o| o.remove(*name));
            let v = v.as_ref().and_then(Value::as_str).unwrap_or_default();
            secret.push_str(&format!("{name}=\"{v}\"\n"));
            // Without the key id, which is no secret.
            let key = v.rsplit(':').next().unwrap_or_default();
            self.secrets.push(key.to_string());
        }
        let config = json!({
            "name": "tamma-brain-lite-local",
            "main": main,
            "compatibility_date": "2026-11-01",
            "workers_dev": false,
            "durable_objects": {"bindings": [{"name": "SEATS", "class_name": "SeatObject"}]},
            "migrations": [{"tag": "v1", "new_sqlite_classes": ["SeatObject"]}],
            "r2_buckets": [{"binding": "PACKS", "bucket_name": BUCKET}],
            "vars": plain,
        });
        let mut list = String::new();
        for (i, (key, bytes)) in objects.iter().enumerate() {
            let file = format!("object-{i}");
            write_private(&self.dir.join(&file), bytes)?;
            list.push_str(&format!("{file} {BUCKET}/{key}\n"));
        }
        write_private(&self.dir.join("objects"), list.as_bytes())?;
        write_private(&self.dir.join(".dev.vars"), secret.as_bytes())?;
        write_private(
            &self.dir.join("wrangler.json"),
            config.to_string().as_bytes(),
        )?;
        let mut home = fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut home, 0o700);
        home.create(self.dir.join("home"))?;
        match &mut self.child.stdin {
            Some(i) => i.write_all(b"go\n"),
            None => Ok(()),
        }
    }

    /// The end of what the Worker and wrangler wrote.
    pub fn log(&self) -> String {
        // What the Worker logged takes a moment to arrive.
        std::thread::sleep(Duration::from_millis(500));
        let text = fs::read(self.dir.join("wrangler.log")).unwrap_or_default();
        let text = String::from_utf8_lossy(&text);
        let lines: Vec<&str> = text.lines().collect();
        redact(
            &lines[lines.len().saturating_sub(40)..].join("\n"),
            &self.secrets,
        )
    }

    /// The system gives wrangler its ports, as one picked here could be taken
    /// before wrangler gets to it. Wrangler says which it was given.
    fn wait_ready(&mut self) -> Result<(), String> {
        let until = Instant::now() + START_TIMEOUT;
        loop {
            let log = fs::read(self.dir.join("wrangler.log")).unwrap_or_default();
            if let Some(base) = ready_on(&String::from_utf8_lossy(&log)) {
                let url = format!("{base}/healthz");
                if self.http.get(url).send().is_ok_and(|r| r.status() == 200) {
                    self.base = base;
                    return Ok(());
                }
            }
            if Instant::now() > until || self.dir.join("stopped").exists() {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_address_is_read_once_its_line_is_whole() {
        let log = "Starting local server...\n[wrangler:info] Ready on http://127.0.0.1:5";
        assert_eq!(ready_on(log), None);
        let log = format!("{log}1234\nGET /healthz 200 OK\n");
        assert_eq!(ready_on(&log).as_deref(), Some("http://127.0.0.1:51234"));
        assert_eq!(ready_on("Ready on http://127.0.0.1:99999\n"), None);
    }

    #[test]
    fn secrets_and_the_starts_of_them_are_hidden() {
        let key = "abcdefghijklmnopqrstuvwxyz".to_string();
        let text = format!("A={key} B=abcdefghijkl... C=abcdefg other");
        assert_eq!(
            redact(&text, &[key]),
            "A=[hidden] B=[hidden]... C=abcdefg other"
        );
    }

    #[test]
    fn nothing_of_an_account_is_passed_on() {
        for name in [
            "CLOUDFLARE_API_TOKEN",
            "CF_API_KEY",
            "WRANGLER_CF_AUTHORIZATION_TOKEN",
            "WRANGLER_HOME",
            "HOME",
            "XDG_CONFIG_HOME",
            "NODE_OPTIONS",
            "GITHUB_TOKEN",
        ] {
            assert!(!keeps(name), "{name}");
        }
        assert!(keeps("PATH") && keeps("npm_config_cache"));
    }

    #[test]
    fn a_missing_another_or_an_old_worker_build_is_refused() {
        let tmp = tempfile::tempdir().expect("dir");
        let home = tmp.path().join("tamma-brain-lite-worker");
        let build = home.join("build");
        let core = tmp.path().join("tamma-brain-core/src");
        fs::create_dir_all(&build).expect("dir");
        fs::create_dir_all(&core).expect("dir");
        let refused = || built_worker(&build).expect_err("refused");
        assert!(refused().contains("not found"));
        fs::write(build.join("index.js"), "").expect("write");
        let about = |v: &str| json!({"version": v}).to_string();
        fs::write(build.join("package.json"), about("0.0.1")).expect("write");
        assert!(refused().contains("is version 0.0.1"));
        fs::write(build.join("package.json"), about(GATEWAY_VERSION)).expect("write");
        fs::write(core.join("lib.rs"), "").expect("write");
        let later = SystemTime::now() + Duration::from_secs(60);
        let f = fs::File::options().write(true).open(core.join("lib.rs"));
        f.expect("open").set_modified(later).expect("time");
        // Away from its source there is nothing to compare it with.
        assert!(built_worker(&build).is_ok());
        fs::write(home.join("wrangler.toml"), "").expect("write");
        assert!(refused().contains("older than its source (tamma-brain-core)"));
    }
}
