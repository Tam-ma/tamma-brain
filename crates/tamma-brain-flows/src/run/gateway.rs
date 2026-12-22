//! A local Lite gateway: the real Worker in workerd, on this computer only.
//!
//! Only two wrangler commands are ever run, both with `--local`: put an object
//! in the local R2, and `dev`. Every key is made for the run and thrown away.
//! Wrangler gets an empty home directory and none of this process's other
//! environment, so it finds no account to use.

use std::{
    cell::Cell,
    collections::BTreeMap,
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, RecvTimeoutError},
        Arc,
    },
    time::{Duration, Instant, SystemTime},
};

use ed25519_dalek::SigningKey;
use rand::rngs::OsRng;
use serde_json::{json, Value};
use tamma_brain_core::{
    auth::{client, key_thumbprint, Confirmation, SeatClaims},
    flow_store::{build_store, sign_index, FlowIndex, IndexedWorkflow, INDEX_FILE},
    now_ms,
    requires::GATEWAY_VERSION,
    util::{b64d, b64e},
};
use tamma_brain_lite::packs::TARGET;
use tamma_brain_protocol::{CellPool, SeatTier, DPOP_HEADER, LITE_FLOWS_PATH};

use super::{supervisor, Stop};

/// Run with `npx`, at the version the deploy uses, when none is bundled.
pub const WRANGLER: &str = "npx --yes wrangler@4.169.1";
/// Where a release has wrangler installed, beside this program
/// (`wrangler/package.json` pins the same version).
const BUNDLED: &str = "wrangler/node_modules/wrangler/bin/wrangler.js";
const BUCKET: &str = "tamma-brain-lite-local";
const CHANNEL: &str = "local";
const KEY_ID: &str = "local";
const ISSUER: &str = "local";
/// From when wrangler is installed.
const START_TIMEOUT: Duration = Duration::from_secs(90);
/// `npx` downloads wrangler once, and runs side by side wait for each other.
const INSTALL_TIMEOUT: Duration = Duration::from_secs(600);

/// Where requests go: path, headers and body in, status and body out.
pub trait Gateway {
    fn post(
        &self,
        path: &str,
        headers: &[(String, String)],
        body: &[u8],
    ) -> Result<(u16, Value), String>;

    fn get(&self, path: &str, headers: &[(String, String)]) -> Result<(u16, Value), String>;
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
            "FLOW_CHANNEL": CHANNEL,
            "SEAT_ISSUER": ISSUER,
            "SEAT_AUDIENCE": ISSUER,
            "SEAT_PUBKEYS": format!("local:{}", b64e(self.seat.verifying_key().as_bytes())),
            "FLOW_PUBKEYS": format!("{KEY_ID}:{}", b64e(self.pack.verifying_key().as_bytes())),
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

    /// The flow store that has `pack_json` as its only pack, `tag`. The local
    /// Worker trusts this run's key alone, and no other Worker trusts it.
    pub fn objects(&self, tag: &str, pack_json: &str) -> Vec<(String, Vec<u8>)> {
        self.objects_turning_off(tag, pack_json, &[])
    }

    /// The same, with the index turning off the pack's workflows `off`
    /// (`"workflows": {"<id>": {"enabled": false}}`).
    pub fn objects_turning_off(
        &self,
        tag: &str,
        pack_json: &str,
        off: &[&str],
    ) -> Vec<(String, Vec<u8>)> {
        let (id, version) = tag.split_once('@').unwrap_or((tag, ""));
        let flows = [(id, version, pack_json.as_bytes(), BTreeMap::new())];
        let mut files = build_store(TARGET, CHANNEL, 1, &flows, KEY_ID, &self.pack);
        if !off.is_empty() {
            let mut index = signed_index(&files[INDEX_FILE]);
            if let Some(flow) = index.flows.get_mut(id) {
                for w in off {
                    flow.workflows
                        .insert(w.to_string(), IndexedWorkflow { enabled: false });
                }
            }
            files.insert(INDEX_FILE.into(), sign_index(&index, KEY_ID, &self.pack));
        }
        files
            .into_iter()
            .map(|(path, bytes)| (format!("{CHANNEL}/{path}"), bytes))
            .collect()
    }
}

/// The index in an envelope [`build_store`] made.
fn signed_index(envelope: &[u8]) -> FlowIndex {
    let envelope: Value = serde_json::from_slice(envelope).unwrap_or_default();
    let payload = envelope["payload"]
        .as_str()
        .and_then(b64d)
        .unwrap_or_default();
    serde_json::from_slice(&payload).expect("build_store signs an index")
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
        let mut headers = self.signed_in("POST", path);
        headers.push(("content-type".into(), "application/json".into()));
        let body = serde_json::to_vec(body).map_err(|e| e.to_string())?;
        self.gateway.post(path, &headers, &body)
    }

    /// A GET with the seat's bearer and a DPoP proof, and `extra` headers.
    pub fn get(&mut self, path: &str, extra: &[(&str, &str)]) -> Result<(u16, Value), String> {
        let mut headers = self.signed_in("GET", path);
        headers.extend(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        self.gateway.get(path, &headers)
    }

    /// The bearer and a DPoP proof for `method` on `path`.
    fn signed_in(&mut self, method: &str, path: &str) -> Vec<(String, String)> {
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
        let proof = client::dpop_proof(&self.device, DEVICE, method, path, &self.bearer, now);
        vec![
            ("authorization".into(), format!("Bearer {}", self.bearer)),
            (DPOP_HEADER.to_string(), proof),
        ]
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
    stop: Arc<AtomicBool>,
    starting: Cell<bool>,
}

/// The vars that are secrets: given to the Worker as secrets, so wrangler does
/// not print them.
const SECRETS: &[&str] = &["TOKEN_KEYS", "WATERMARK_KEY", "ADMIN_TOKEN_SHA256"];

/// What wrangler gets of this process's environment. Everything else is left
/// out, an account's credentials above all.
fn keeps(name: &str) -> bool {
    let n = name.to_ascii_uppercase();
    matches!(
        n.as_str(),
        "PATH"
            | "TMPDIR"
            | "LANG"
            | "LC_ALL"
            | "LC_CTYPE"
            | "TERM"
            | "HTTP_PROXY"
            | "HTTPS_PROXY"
            | "NO_PROXY"
            | "NODE_EXTRA_CA_CERTS"
            // Where npm gets packages. Not all it can be told: `node_options`
            // would reach wrangler.
            | "NPM_CONFIG_CACHE"
            | "NPM_CONFIG_REGISTRY"
            | "NPM_CONFIG_CAFILE"
            | "NPM_CONFIG_OFFLINE"
            | "NPM_CONFIG_PREFER_OFFLINE"
    )
        // Where Windows keeps itself; programs do not start without them.
        || (cfg!(windows)
            && matches!(
                n.as_str(),
                "SYSTEMROOT"
                    | "SYSTEMDRIVE"
                    | "WINDIR"
                    | "COMSPEC"
                    | "PATHEXT"
                    | "TEMP"
                    | "TMP"
                    | "PROGRAMDATA"
                    | "PROGRAMFILES"
                    | "PROGRAMFILES(X86)"
                    | "NUMBER_OF_PROCESSORS"
                    | "PROCESSOR_ARCHITECTURE"
            ))
}

/// Only what wrangler may see of this process's environment. The supervisor
/// adds an empty home, where wrangler finds no sign-in and npm no settings.
/// `npx` keeps its cache, so it can work offline.
fn offline(cmd: &mut Command) {
    cmd.env_clear();
    cmd.envs(std::env::vars_os().filter(|(k, _)| keeps(&k.to_string_lossy())));
    let var = |name: &str| std::env::var_os(name).map(PathBuf::from);
    if var("npm_config_cache").is_some() || var("NPM_CONFIG_CACHE").is_some() {
        return;
    }
    let cache = if cfg!(windows) {
        var("LOCALAPPDATA").map(|d| d.join("npm-cache"))
    } else {
        var("HOME").map(|d| d.join(".npm"))
    };
    cmd.envs(cache.map(|d| ("npm_config_cache", d)));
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

/// The wrangler command as words: `--wrangler`, else the one bundled beside
/// this program, started by `node` (`--node`, else the one on the PATH), else
/// [`WRANGLER`]. `--node` without a bundled wrangler is a mistake.
pub fn wrangler_command(given: Option<&str>, node: Option<&Path>) -> Result<Vec<String>, String> {
    // Where the program is, not a link to it.
    let exe = std::env::current_exe().and_then(fs::canonicalize);
    let exe = exe.map_err(|e| e.to_string())?;
    let beside = exe.parent().map(|d| d.join(BUNDLED));
    // wrangler runs in another directory.
    let node = node
        .map(std::path::absolute)
        .transpose()
        .map_err(|e| format!("--node: {e}"))?;
    wrangler_from(given, node.as_deref(), beside.filter(|p| p.is_file()))
}

fn wrangler_from(
    given: Option<&str>,
    node: Option<&Path>,
    bundled: Option<PathBuf>,
) -> Result<Vec<String>, String> {
    match (given, bundled) {
        (Some(_), _) if node.is_some() => {
            Err("--node is for the bundled wrangler, not --wrangler".into())
        }
        (Some(cmd), _) => words(cmd),
        (None, Some(js)) => {
            let node = node.map_or_else(|| "node".into(), |n| n.to_string_lossy().into_owned());
            let js = supervisor::plain(js.canonicalize().unwrap_or(js));
            Ok(vec![node, js.to_string_lossy().into_owned()])
        }
        (None, None) if node.is_some() => {
            Err("--node: no wrangler is bundled beside this program".into())
        }
        (None, None) => words(WRANGLER),
    }
}

/// `--wrangler` as words: split at spaces, except between double quotes.
fn words(command: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut word: Option<String> = None;
    let mut quoted = false;
    for c in command.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                word.get_or_insert_default();
            }
            c if c.is_whitespace() && !quoted => out.extend(word.take()),
            c => word.get_or_insert_default().push(c),
        }
    }
    out.extend(word);
    match out.first() {
        _ if quoted => Err("--wrangler has a quote that does not end".into()),
        Some(w) if !w.is_empty() => Ok(out),
        _ => Err("--wrangler is empty".into()),
    }
}

/// The built Worker's entry file, if it is a build of this runner's version
/// and, inside a checkout, not older than the source.
fn built_worker(worker: &Path) -> Result<PathBuf, String> {
    let main = worker.join("index.js");
    let found = main.canonicalize();
    let main = found.map_err(|_| format!("{} not found; {BUILD_WORKER}", main.display()))?;
    let main = supervisor::plain(main);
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
            for part in ["Cargo.toml", "src"] {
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
    /// `worker` is the built Worker (`worker-build --release`). Once `stop` is
    /// set, this gives up at once, and so does every request until
    /// [`Self::started`].
    pub fn start(
        worker: &Path,
        wrangler: &[String],
        vars: &Value,
        objects: &[(String, Vec<u8>)],
        stop: Arc<AtomicBool>,
    ) -> Result<Self, Stop> {
        let runner = std::env::current_exe()
            .map_err(|e| Stop::failed("RUNNER.GATEWAY", format!("local gateway: {e}")))?;
        Self::start_with(&runner, worker, wrangler, vars, objects, stop)
    }

    /// The same, with `runner`, a `tamma-brain-flows` program, as the
    /// supervisor: for tests, where this process is the test harness.
    pub fn start_with(
        runner: &Path,
        worker: &Path,
        wrangler: &[String],
        vars: &Value,
        objects: &[(String, Vec<u8>)],
        stop: Arc<AtomicBool>,
    ) -> Result<Self, Stop> {
        let failed = |e: String| Stop::failed("RUNNER.GATEWAY", e);
        let mut gateway =
            Self::spawn(runner, worker, wrangler, vars, objects, stop).map_err(failed)?;
        let mut until = Instant::now() + INSTALL_TIMEOUT;
        let mut installed = false;
        loop {
            if !installed && gateway.dir.join(supervisor::INSTALLED).exists() {
                installed = true;
                until = Instant::now() + START_TIMEOUT;
            }
            let ready = gateway.ready(until);
            if gateway.stop.load(Ordering::SeqCst) {
                return Err(Stop::Aborted);
            }
            if ready.map_err(failed)? {
                return Ok(gateway);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// The run begins: from here on it is the run that is stopped.
    pub fn started(&self) {
        self.starting.set(false);
    }

    /// Where workerd keeps the run's Durable Objects and R2 (`--persist-to`).
    pub fn state_dir(&self) -> PathBuf {
        self.dir.join(supervisor::STATE)
    }

    fn spawn(
        runner: &Path,
        worker: &Path,
        wrangler: &[String],
        vars: &Value,
        objects: &[(String, Vec<u8>)],
        stop: Arc<AtomicBool>,
    ) -> Result<Self, String> {
        let io = |e: std::io::Error| format!("local gateway: {e}");
        let main = built_worker(worker)?;
        let http = reqwest::blocking::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| e.to_string())?;

        // The supervisor makes the directory, so that there is none without
        // someone to delete it.
        let mut c = supervisor::command_of(runner, wrangler);
        offline(&mut c);
        c.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut gateway = Self {
            child: c.spawn().map_err(io)?,
            dir: PathBuf::new(),
            secrets: Vec::new(),
            base: String::new(),
            http,
            stop,
            starting: Cell::new(true),
        };
        let mut line = String::new();
        if let Some(out) = gateway.child.stdout.take() {
            BufReader::new(out).read_line(&mut line).map_err(io)?;
        }
        gateway.dir = match line.strip_suffix('\n') {
            Some(dir) if !dir.is_empty() => dir.into(),
            _ => return Err("local gateway: no directory for the run".into()),
        };
        gateway.prepare(&main, vars, objects).map_err(io)?;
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
            "r2_buckets": [{"binding": "FLOWS", "bucket_name": BUCKET}],
            "vars": plain,
        });
        let mut list = String::new();
        for (i, (key, bytes)) in objects.iter().enumerate() {
            let file = format!("object-{i}");
            write_private(&self.dir.join(&file), bytes)?;
            list.push_str(&format!("{file} {BUCKET}/{key}\n"));
        }
        write_private(&self.dir.join(supervisor::OBJECTS), list.as_bytes())?;
        write_private(&self.dir.join(".dev.vars"), secret.as_bytes())?;
        write_private(
            &self.dir.join("wrangler.json"),
            config.to_string().as_bytes(),
        )?;
        match &mut self.child.stdin {
            Some(i) => i.write_all(b"go\n"),
            None => Ok(()),
        }
    }

    /// The end of what the Worker and wrangler wrote.
    pub fn log(&self) -> String {
        // What the Worker logged takes a moment to arrive.
        std::thread::sleep(Duration::from_millis(500));
        let text = fs::read(self.dir.join(supervisor::LOG)).unwrap_or_default();
        let text = String::from_utf8_lossy(&text);
        let lines: Vec<&str> = text.lines().collect();
        redact(
            &lines[lines.len().saturating_sub(40)..].join("\n"),
            &self.secrets,
        )
    }

    /// The system gives wrangler its ports, as one picked here could be taken
    /// before wrangler gets to it. Wrangler says which it was given.
    fn ready(&mut self, until: Instant) -> Result<bool, String> {
        let log = fs::read(self.dir.join(supervisor::LOG)).unwrap_or_default();
        if let Some(base) = ready_on(&String::from_utf8_lossy(&log)) {
            let health = self.http.get(format!("{base}/healthz"));
            let health = self.send(health);
            if health.is_ok_and(|r| r.0 == 200) {
                let flows = self.send(self.http.get(format!("{base}{LITE_FLOWS_PATH}")));
                self.base = base;
                return match flows {
                    Ok((200, _)) => Ok(true),
                    _ => Err(format!(
                        "the local gateway does not read the pack:\n{}",
                        self.log()
                    )),
                };
            }
        }
        if Instant::now() > until || self.dir.join(supervisor::STOPPED).exists() {
            return Err(format!("the local gateway did not start:\n{}", self.log()));
        }
        Ok(false)
    }

    /// Status and body.
    fn send(&self, r: reqwest::blocking::RequestBuilder) -> Result<(u16, Vec<u8>), String> {
        let work = move || {
            let r = r.send().map_err(|e| format!("local gateway: {e}"))?;
            let status = r.status().as_u16();
            let bytes = r.bytes().map_err(|e| format!("local gateway: {e}"))?;
            Ok((status, bytes.to_vec()))
        };
        if !self.starting.get() {
            return work();
        }
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || tx.send(work()));
        loop {
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(r) => return r,
                Err(RecvTimeoutError::Timeout) if !self.stop.load(Ordering::SeqCst) => {}
                Err(_) => return Err("local gateway: stopped".into()),
            }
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
        let r = self.http.post(format!("{}{path}", self.base));
        self.answer(r.body(body.to_vec()), headers)
    }

    fn get(&self, path: &str, headers: &[(String, String)]) -> Result<(u16, Value), String> {
        let r = self.http.get(format!("{}{path}", self.base));
        self.answer(r, headers)
    }
}

impl Workerd {
    fn answer(
        &self,
        mut r: reqwest::blocking::RequestBuilder,
        headers: &[(String, String)],
    ) -> Result<(u16, Value), String> {
        for (k, v) in headers {
            r = r.header(k, v);
        }
        let (status, bytes) = self.send(r)?;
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
        while Instant::now() < until {
            match self.child.try_wait() {
                Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                Ok(Some(s)) if s.success() => return,
                _ => break,
            }
        }
        // It goes on trying without this process.
        eprintln!("{} is not deleted yet", self.dir.display());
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
    fn paths_and_the_wrangler_command_can_be_windows_ones() {
        let is = |a: &str, b: &str| assert_eq!(supervisor::plain(a.into()), PathBuf::from(b));
        is(r"\\?\C:\a b\index.js", r"C:\a b\index.js");
        is(r"\\?\UNC\host\share\x", r"\\host\share\x");
        is("/a/b", "/a/b");
        let split = |s: &str| words(s).expect("words");
        assert_eq!(split(" npx  --yes x "), ["npx", "--yes", "x"]);
        let quoted = r#""C:\Program Files\node.exe" --dir="a b" """#;
        assert_eq!(
            split(quoted),
            [r"C:\Program Files\node.exe", "--dir=a b", ""]
        );
        for bad in ["", "  ", r#""""#, r#"npx "a b"#] {
            assert!(words(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_bundled_wrangler_is_used_unless_another_is_given() {
        let tmp = tempfile::tempdir().expect("dir");
        let js = tmp.path().join("wrangler.js");
        fs::write(&js, "").expect("write");
        let js_text = supervisor::plain(js.canonicalize().expect("path"))
            .to_string_lossy()
            .into_owned();
        let node = Path::new("/opt/my node/bin/node");
        let from =
            |given, node, bundled: bool| wrangler_from(given, node, bundled.then(|| js.clone()));
        assert_eq!(
            from(None, None, false).expect("npx"),
            words(WRANGLER).expect("words")
        );
        assert_eq!(
            from(None, None, true).expect("bundled"),
            ["node".to_string(), js_text.clone()]
        );
        assert_eq!(
            from(None, Some(node), true).expect("bundled"),
            [node.to_string_lossy().into_owned(), js_text]
        );
        assert_eq!(from(Some("w x"), None, true).expect("given"), ["w", "x"]);
        assert!(from(Some("w"), Some(node), true).is_err());
        assert!(from(None, Some(node), false).is_err());
    }

    /// Releases install `wrangler/package.json`: the same version as npx.
    #[test]
    fn the_bundled_wrangler_is_the_pinned_version() {
        let package: Value =
            serde_json::from_str(include_str!("../../wrangler/package.json")).expect("json");
        let lock: Value =
            serde_json::from_str(include_str!("../../wrangler/package-lock.json")).expect("json");
        let version = WRANGLER.rsplit_once('@').expect("version").1;
        assert_eq!(package["dependencies"]["wrangler"], version);
        assert_eq!(
            lock["packages"]["node_modules/wrangler"]["version"],
            version
        );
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
            "NPM_CONFIG_NODE_OPTIONS",
            "npm_config_userconfig",
            "NPM_CONFIG__AUTH",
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
