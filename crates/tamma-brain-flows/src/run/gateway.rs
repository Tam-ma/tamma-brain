//! A local Lite gateway: the real Worker in workerd, on this computer only.
//!
//! Only two wrangler commands are ever run, both with `--local`: put an object
//! in the local R2, and `dev`. Every key is made for the run and thrown away.
//! Wrangler gets an empty home directory and none of this process's other
//! environment, so it finds no account to use.

use std::{
    collections::BTreeMap,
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
    flow_store::build_store,
    now_ms,
    requires::GATEWAY_VERSION,
    util::b64e,
};
use tamma_brain_lite::packs::TARGET;
use tamma_brain_protocol::{CellPool, SeatTier, DPOP_HEADER, LITE_FLOWS_PATH};

use super::{supervisor, Stop};

/// Run with `npx`, at the version the deploy uses.
pub const WRANGLER: &str = "npx --yes wrangler@4.169.1";
const BUCKET: &str = "tamma-brain-lite-local";
const CHANNEL: &str = "local";
const KEY_ID: &str = "local";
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
        let (id, version) = tag.split_once('@').unwrap_or((tag, ""));
        let flows = [(id, version, pack_json.as_bytes(), BTreeMap::new())];
        build_store(TARGET, CHANNEL, 1, &flows, KEY_ID, &self.pack)
            .into_iter()
            .map(|(path, bytes)| (format!("{CHANNEL}/{path}"), bytes))
            .collect()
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

/// `wrangler` with no way to an account: an empty home, where it finds no
/// sign-in. `npx` keeps its cache, so it can work offline.
fn offline(cmd: &mut Command, dir: &Path) {
    cmd.env_clear();
    cmd.envs(std::env::vars_os().filter(|(k, _)| keeps(&k.to_string_lossy())));
    let var = |name: &str| std::env::var_os(name).map(PathBuf::from);
    let own = var(if cfg!(windows) { "USERPROFILE" } else { "HOME" });
    let cache = match var("LOCALAPPDATA").filter(|_| cfg!(windows)) {
        Some(d) => Some(d.join("npm-cache")),
        None => own.as_ref().map(|h| h.join(".npm")),
    };
    let config = own.map(|h| h.join(".npmrc"));
    for (name, file) in [("cache", cache), ("userconfig", config)] {
        let lower = format!("npm_config_{name}");
        let set = var(&lower).or_else(|| var(&lower.to_uppercase()));
        if let (None, Some(file)) = (set, file) {
            cmd.env(lower, file);
        }
    }
    let home = dir.join("home");
    if cfg!(windows) {
        cmd.env("USERPROFILE", &home)
            .env("APPDATA", home.join("Roaming"))
            .env("LOCALAPPDATA", home.join("Local"));
    }
    cmd.env("HOME", home)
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

/// A resolved path without the `\\?\` Windows puts before it, which Node does
/// not take.
fn plain(p: PathBuf) -> PathBuf {
    let Some(rest) = p.to_str().and_then(|s| s.strip_prefix(r"\\?\")) else {
        return p;
    };
    match rest.strip_prefix(r"UNC\") {
        Some(share) => format!(r"\\{share}").into(),
        None => rest.into(),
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
    let main = plain(main);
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
    /// `worker` is the built Worker (`worker-build --release`). `stop` is asked
    /// all the while whether to give up.
    pub fn start(
        worker: &Path,
        wrangler: &str,
        vars: &Value,
        objects: &[(String, Vec<u8>)],
        stop: &mut dyn FnMut() -> bool,
    ) -> Result<Self, Stop> {
        let failed = |e: String| Stop::failed("RUNNER.GATEWAY", e);
        let mut gateway = Self::spawn(worker, wrangler, vars, objects).map_err(failed)?;
        let until = Instant::now() + START_TIMEOUT;
        while !gateway.ready(until).map_err(failed)? {
            if stop() {
                return Err(Stop::Aborted);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        Ok(gateway)
    }

    fn spawn(
        worker: &Path,
        wrangler: &str,
        vars: &Value,
        objects: &[(String, Vec<u8>)],
    ) -> Result<Self, String> {
        let io = |e: std::io::Error| format!("local gateway: {e}");
        let main = built_worker(worker)?;
        let wrangler = words(wrangler)?;
        let mut private = tempfile::Builder::new();
        private.prefix("tamma-flow-runner-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            private.permissions(fs::Permissions::from_mode(0o700));
        }
        let tmp = private.tempdir().map_err(io)?;
        let dir = plain(tmp.path().canonicalize().map_err(io)?);

        // The supervisor comes first: from here on it cleans up.
        let mut c = supervisor::command(&dir, &wrangler).map_err(io)?;
        offline(&mut c, &dir);
        // Not in `dir`: Windows does not delete a directory someone is in.
        if let Some(parent) = dir.parent() {
            c.current_dir(parent);
        }
        c.stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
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
        let mut home = fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut home, 0o700);
        home.recursive(true);
        // npx on Windows wants `Roaming/npm` to be there.
        for d in ["home", "home/Local", "home/Roaming/npm"] {
            if d == "home" || cfg!(windows) {
                home.create(self.dir.join(d))?;
            }
        }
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
            let health = health.timeout(Duration::from_secs(5)).send();
            if health.is_ok_and(|r| r.status() == 200) {
                let flows = self.http.get(format!("{base}{LITE_FLOWS_PATH}")).send();
                self.base = base;
                return match flows.map(|r| r.status()) {
                    Ok(s) if s == 200 => Ok(true),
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
    fn paths_and_the_wrangler_command_can_be_windows_ones() {
        let is = |a: &str, b: &str| assert_eq!(plain(a.into()), PathBuf::from(b));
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
