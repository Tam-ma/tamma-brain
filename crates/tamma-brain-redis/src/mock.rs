//! In-process RESP2 mock Redis server for tests (feature `mock`).
//!
//! Speaks real RESP2 over TCP so the production client code path (pool,
//! `redis` crate encoding, `EVALSHA` → `NOSCRIPT` → `SCRIPT LOAD` fallback)
//! is exercised end to end without an external daemon. It implements the
//! handful of commands the stores use, and emulates the crate's Lua
//! [`scripts`](crate::scripts) natively (recognised by SHA-1), mirroring their
//! semantics step by step. The real Lua is covered by the `#[ignore]`d live
//! tests (`TEST_REDIS_URL`).
//!
//! The parser is strictly bounded: header lines ≤ 64 bytes, ≤ 64 arguments
//! per command and ≤ 1 MiB per bulk argument; anything else closes the
//! connection.

use std::{
    collections::{HashMap, HashSet},
    io::{BufRead, BufReader, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, MutexGuard,
    },
    thread,
    time::{Duration, Instant},
};

use crate::{github, scripts};

const MAX_LINE: usize = 64;
const MAX_ARGS: usize = 2048;
const MAX_BULK: usize = 1 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScriptKind {
    IdemStore,
    TerminalClaim,
    HeadWrite,
    HeadAndTerminal,
    RootClose,
    EraseChunk,
    EraseRoot,
    ContinueCommit,
    DeviceRegister,
    DeviceRevoke,
    DeviceErase,
    PinCas,
    PinDelete,
    CellUpsert,
    CellSeed,
    CellSetStatus,
    GithubBind,
    GithubLinkInstallation,
    GithubUnbind,
    GithubUnbindIfLinked,
    GithubCleanPrevLink,
    GithubUnlinkSeatLink,
}

type Fields = HashMap<Vec<u8>, Vec<u8>>;

#[derive(Debug, Clone)]
enum Data {
    Str(Vec<u8>),
    Hash(Fields),
    Set(HashSet<Vec<u8>>),
    ZSet(HashMap<Vec<u8>, i64>),
}

#[derive(Debug, Clone)]
struct Entry {
    data: Data,
    expires: Option<Instant>,
}

#[derive(Default)]
struct Db {
    map: HashMap<Vec<u8>, Entry>,
    loaded: HashSet<String>,
}

enum Reply {
    Ok,
    Simple(&'static str),
    Err(String),
    Int(i64),
    Bulk(Vec<u8>),
    Nil,
    Array(Vec<Reply>),
}

impl Reply {
    fn encode(&self, out: &mut Vec<u8>) {
        match self {
            Reply::Ok => out.extend_from_slice(b"+OK\r\n"),
            Reply::Simple(s) => {
                out.push(b'+');
                out.extend_from_slice(s.as_bytes());
                out.extend_from_slice(b"\r\n");
            }
            Reply::Err(e) => {
                out.push(b'-');
                out.extend_from_slice(e.replace(['\r', '\n'], " ").as_bytes());
                out.extend_from_slice(b"\r\n");
            }
            Reply::Int(n) => out.extend_from_slice(format!(":{n}\r\n").as_bytes()),
            Reply::Bulk(b) => {
                out.extend_from_slice(format!("${}\r\n", b.len()).as_bytes());
                out.extend_from_slice(b);
                out.extend_from_slice(b"\r\n");
            }
            Reply::Nil => out.extend_from_slice(b"$-1\r\n"),
            Reply::Array(items) => {
                out.extend_from_slice(format!("*{}\r\n", items.len()).as_bytes());
                for i in items {
                    i.encode(out);
                }
            }
        }
    }
}

fn wrong_type() -> Reply {
    Reply::Err("WRONGTYPE Operation against a key holding the wrong kind of value".into())
}

struct Shared {
    db: Mutex<Db>,
    scripts: HashMap<String, ScriptKind>,
    fail: AtomicBool,
    /// If > 0, decremented on each command; when it hits 0, flips `fail` to true.
    fail_after: AtomicU64,
    /// Optional substring matcher for named-operation failure injection.
    fail_match: Mutex<Option<(String, Arc<std::sync::atomic::AtomicUsize>)>>,
    /// Custom reply for `CLIENT LIST` (defaults to one valid client line).
    client_list: Mutex<Option<Vec<u8>>>,
    stop: AtomicBool,
    commands: AtomicU64,
}

impl Shared {
    fn db(&self) -> MutexGuard<'_, Db> {
        self.db.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// A running mock server. Dropping it stops accepting new connections.
pub struct MockRedis {
    addr: SocketAddr,
    shared: Arc<Shared>,
}

fn script_hash(src: &str) -> String {
    redis::Script::new(src).get_hash().to_string()
}

impl MockRedis {
    /// Bind to an ephemeral loopback port and start serving.
    pub fn start() -> std::io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let idem_src = scripts::idem_store_script();
        let term_src = scripts::terminal_claim_script();
        let head_src = scripts::head_write_script();
        let close_src = scripts::root_close_script();
        let erase_chunk_src = scripts::erase_chunk_script();
        let erase_root_src = scripts::erase_root_script();
        let continue_src = scripts::continue_commit_script();
        let scripts = [
            (idem_src.as_str(), ScriptKind::IdemStore),
            (term_src.as_str(), ScriptKind::TerminalClaim),
            (head_src.as_str(), ScriptKind::HeadWrite),
            (scripts::HEAD_AND_TERMINAL, ScriptKind::HeadAndTerminal),
            (close_src.as_str(), ScriptKind::RootClose),
            (erase_chunk_src.as_str(), ScriptKind::EraseChunk),
            (erase_root_src.as_str(), ScriptKind::EraseRoot),
            (continue_src.as_str(), ScriptKind::ContinueCommit),
            (scripts::DEVICE_REGISTER, ScriptKind::DeviceRegister),
            (scripts::DEVICE_REVOKE, ScriptKind::DeviceRevoke),
            (scripts::DEVICE_ERASE, ScriptKind::DeviceErase),
            (scripts::PIN_CAS, ScriptKind::PinCas),
            (scripts::PIN_DELETE, ScriptKind::PinDelete),
            (scripts::CELL_UPSERT, ScriptKind::CellUpsert),
            (scripts::CELL_SEED, ScriptKind::CellSeed),
            (scripts::CELL_SET_STATUS, ScriptKind::CellSetStatus),
            (github::BIND, ScriptKind::GithubBind),
            (
                github::LINK_INSTALLATION,
                ScriptKind::GithubLinkInstallation,
            ),
            (github::UNBIND, ScriptKind::GithubUnbind),
            (github::UNBIND_IF_LINKED, ScriptKind::GithubUnbindIfLinked),
            (github::CLEAN_PREV_LINK, ScriptKind::GithubCleanPrevLink),
            (github::UNLINK_SEAT_LINK, ScriptKind::GithubUnlinkSeatLink),
        ]
        .into_iter()
        .map(|(src, k)| (script_hash(src), k))
        .collect();
        let shared = Arc::new(Shared {
            db: Mutex::new(Db::default()),
            scripts,
            fail: AtomicBool::new(false),
            fail_after: AtomicU64::new(0),
            fail_match: Mutex::new(None),
            client_list: Mutex::new(Some(b"id=1 addr=127.0.0.1:1\n".to_vec())),
            stop: AtomicBool::new(false),
            commands: AtomicU64::new(0),
        });
        let sh = shared.clone();
        thread::spawn(move || {
            for stream in listener.incoming() {
                if sh.stop.load(Ordering::SeqCst) {
                    break;
                }
                if let Ok(s) = stream {
                    let sh = sh.clone();
                    thread::spawn(move || serve(s, sh));
                }
            }
        });
        Ok(Self { addr, shared })
    }

    /// `redis://127.0.0.1:<port>/`.
    pub fn url(&self) -> String {
        format!("redis://{}/", self.addr)
    }

    /// While `true`, every command gets an `-ERR` reply (outage injection).
    pub fn set_failing(&self, fail: bool) {
        self.shared.fail_after.store(0, Ordering::SeqCst);
        self.shared.fail.store(fail, Ordering::SeqCst);
    }

    /// Allow `n` commands to succeed, then fail every subsequent command until
    /// `set_failing(false)`.
    pub fn fail_after_commands(&self, n: u64) {
        self.shared.fail.store(false, Ordering::SeqCst);
        self.shared.fail_after.store(n, Ordering::SeqCst);
    }

    /// Fail any command whose command name or any argument contains `needle`,
    /// incrementing and returning a hit counter. Pass `None` to clear.
    pub fn fail_matching(&self, needle: Option<&str>) -> Arc<std::sync::atomic::AtomicUsize> {
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut g = self
            .shared
            .fail_match
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        *g = needle.map(|n| (n.to_string(), hits.clone()));
        hits
    }

    /// Override the bulk reply returned for `CLIENT LIST`. `None` returns an error.
    pub fn set_client_list_reply(&self, reply: Option<Vec<u8>>) {
        let mut g = self
            .shared
            .client_list
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        *g = reply;
    }

    /// Insert a persistent string key (no TTL) directly into the mock DB.
    pub fn set_raw_no_ttl(&self, key: &str, value: Vec<u8>) {
        self.shared.db().set_str(key.as_bytes(), value, None);
    }

    /// Forget loaded scripts so the next `EVALSHA` gets `NOSCRIPT`
    /// (simulates a Redis restart / failover).
    pub fn flush_scripts(&self) {
        self.shared.db().loaded.clear();
    }

    /// Delete every key.
    pub fn flush_all(&self) {
        self.shared.db().map.clear();
    }

    /// Live (non-expired) key names.
    pub fn key_names(&self) -> Vec<String> {
        let now = Instant::now();
        let mut out: Vec<String> = self
            .shared
            .db()
            .map
            .iter()
            .filter(|(_, e)| e.expires.is_none_or(|t| t > now))
            .map(|(k, _)| String::from_utf8_lossy(k).into_owned())
            .collect();
        out.sort();
        out
    }

    /// Remaining TTL of a key in ms (`None` if missing or persistent).
    pub fn pttl(&self, key_name: &str) -> Option<u64> {
        let now = Instant::now();
        self.shared
            .db()
            .map
            .get(key_name.as_bytes())
            .and_then(|e| e.expires)
            .and_then(|t| t.checked_duration_since(now))
            .map(|d| d.as_millis() as u64)
    }

    /// Expire a key immediately (simulates TTL elapse).
    pub fn expire_now(&self, key_name: &str) {
        self.shared.db().map.remove(key_name.as_bytes());
    }

    /// Total commands served (all connections).
    pub fn command_count(&self) -> u64 {
        self.shared.commands.load(Ordering::Relaxed)
    }
}

impl Drop for MockRedis {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        // Unblock the accept loop.
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(100));
    }
}

// ---------------------------------------------------------------------------
// Protocol
// ---------------------------------------------------------------------------

/// Read one `\r\n`-terminated header line of at most [`MAX_LINE`] bytes.
fn read_line(r: &mut impl BufRead) -> Option<Vec<u8>> {
    let mut line = Vec::with_capacity(16);
    loop {
        let mut b = [0u8; 1];
        r.read_exact(&mut b).ok()?;
        if b[0] == b'\n' {
            if line.last() == Some(&b'\r') {
                line.pop();
                return Some(line);
            }
            return None;
        }
        if line.len() >= MAX_LINE {
            return None;
        }
        line.push(b[0]);
    }
}

fn parse_len(line: &[u8], tag: u8, max: usize) -> Option<usize> {
    let (&first, rest) = line.split_first()?;
    if first != tag {
        return None;
    }
    let n: usize = std::str::from_utf8(rest).ok()?.parse().ok()?;
    (n <= max).then_some(n)
}

/// Read one command (array of bulk strings).
fn read_command(r: &mut impl BufRead) -> Option<Vec<Vec<u8>>> {
    let n = parse_len(&read_line(r)?, b'*', MAX_ARGS)?;
    if n == 0 {
        return None;
    }
    let mut args = Vec::with_capacity(n);
    for _ in 0..n {
        let len = parse_len(&read_line(r)?, b'$', MAX_BULK)?;
        let mut buf = vec![0u8; len + 2];
        r.read_exact(&mut buf).ok()?;
        if &buf[len..] != b"\r\n" {
            return None;
        }
        buf.truncate(len);
        args.push(buf);
    }
    Some(args)
}

fn serve(stream: TcpStream, sh: Arc<Shared>) {
    let _ = stream.set_nodelay(true);
    let Ok(mut writer) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(stream);
    let mut out = Vec::with_capacity(256);
    while let Some(args) = read_command(&mut reader) {
        if sh.stop.load(Ordering::SeqCst) {
            return;
        }
        sh.commands.fetch_add(1, Ordering::Relaxed);
        let countdown = sh.fail_after.load(Ordering::SeqCst);
        if countdown > 0
            && sh
                .fail_after
                .compare_exchange(countdown, countdown - 1, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            && countdown == 1
        {
            sh.fail.store(true, Ordering::SeqCst);
        }
        let matched_fail = {
            let g = sh.fail_match.lock().unwrap_or_else(|p| p.into_inner());
            if let Some((needle, hits)) = g.as_ref() {
                let nb = needle.as_bytes();
                let hit = args.iter().any(|a| a.windows(nb.len()).any(|w| w == nb));
                if hit {
                    hits.fetch_add(1, Ordering::SeqCst);
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        let reply = if sh.fail.load(Ordering::SeqCst) || matched_fail {
            Reply::Err("ERR injected failure".into())
        } else {
            dispatch(&sh, &args)
        };
        out.clear();
        reply.encode(&mut out);
        if writer.write_all(&out).is_err() {
            return;
        }
    }
}

fn upper(b: &[u8]) -> String {
    String::from_utf8_lossy(b).to_ascii_uppercase()
}

fn int_arg(b: &[u8]) -> Option<i64> {
    std::str::from_utf8(b).ok()?.parse().ok()
}

fn dispatch(sh: &Shared, args: &[Vec<u8>]) -> Reply {
    let cmd = upper(&args[0]);
    let rest = &args[1..];
    match cmd.as_str() {
        "PING" => Reply::Simple("PONG"),
        "CLIENT" if rest.first().is_some_and(|a| upper(a) == "ID") => Reply::Int(1),
        "CLIENT" if rest.first().is_some_and(|a| upper(a) == "LIST") => {
            let g = sh.client_list.lock().unwrap_or_else(|p| p.into_inner());
            match g.as_ref() {
                Some(b) => Reply::Bulk(b.clone()),
                None => Reply::Err("ERR CLIENT LIST disabled".into()),
            }
        }
        "CLIENT" | "SELECT" | "AUTH" => Reply::Ok,
        "FLUSHALL" | "FLUSHDB" => {
            sh.db().map.clear();
            Reply::Ok
        }
        "SCRIPT" => match rest.first().map(|s| upper(s)).as_deref() {
            Some("LOAD") if rest.len() == 2 => {
                let src = String::from_utf8_lossy(&rest[1]).into_owned();
                let h = script_hash(&src);
                if !sh.scripts.contains_key(&h) {
                    return Reply::Err("ERR mock: unsupported script".into());
                }
                sh.db().loaded.insert(h.clone());
                Reply::Bulk(h.into_bytes())
            }
            _ => Reply::Err("ERR mock: unsupported SCRIPT subcommand".into()),
        },
        "EVAL" | "EVALSHA" => {
            let Some((head, tail)) = rest.split_first() else {
                return Reply::Err("ERR wrong number of arguments".into());
            };
            let mut db = sh.db();
            let sha = if cmd == "EVAL" {
                let h = script_hash(&String::from_utf8_lossy(head));
                db.loaded.insert(h.clone());
                h
            } else {
                let h = String::from_utf8_lossy(head).to_ascii_lowercase();
                if !db.loaded.contains(&h) {
                    return Reply::Err("NOSCRIPT No matching script. Please use EVAL.".into());
                }
                h
            };
            let Some(kind) = sh.scripts.get(&sha).copied() else {
                return Reply::Err("ERR mock: unsupported script".into());
            };
            let Some((nkeys, tail)) = tail.split_first() else {
                return Reply::Err("ERR wrong number of arguments".into());
            };
            let Some(nkeys) = int_arg(nkeys)
                .and_then(|n| usize::try_from(n).ok())
                .filter(|n| *n <= tail.len())
            else {
                return Reply::Err("ERR bad numkeys".into());
            };
            let (keys, argv) = tail.split_at(nkeys);
            db.purge_expired();
            run_script(&mut db, kind, keys, argv)
        }
        _ => {
            let mut db = sh.db();
            db.purge_expired();
            db.command(&cmd, rest)
        }
    }
}

impl Db {
    fn purge_expired(&mut self) {
        let now = Instant::now();
        self.map.retain(|_, e| e.expires.is_none_or(|t| t > now));
    }

    fn get_str(&self, k: &[u8]) -> Result<Option<Vec<u8>>, Reply> {
        match self.map.get(k).map(|e| &e.data) {
            None => Ok(None),
            Some(Data::Str(v)) => Ok(Some(v.clone())),
            Some(_) => Err(wrong_type()),
        }
    }

    fn set_str(&mut self, k: &[u8], v: Vec<u8>, px: Option<u64>) {
        self.map.insert(
            k.to_vec(),
            Entry {
                data: Data::Str(v),
                expires: px.map(|ms| Instant::now() + Duration::from_millis(ms)),
            },
        );
    }

    fn hash_mut(&mut self, k: &[u8]) -> Result<&mut Fields, Reply> {
        let e = self.map.entry(k.to_vec()).or_insert_with(|| Entry {
            data: Data::Hash(HashMap::new()),
            expires: None,
        });
        match &mut e.data {
            Data::Hash(h) => Ok(h),
            _ => Err(wrong_type()),
        }
    }

    fn hash(&self, k: &[u8]) -> Result<Option<&Fields>, Reply> {
        match self.map.get(k).map(|e| &e.data) {
            None => Ok(None),
            Some(Data::Hash(h)) => Ok(Some(h)),
            Some(_) => Err(wrong_type()),
        }
    }

    fn set(&self, k: &[u8]) -> Result<Option<&HashSet<Vec<u8>>>, Reply> {
        match self.map.get(k).map(|e| &e.data) {
            None => Ok(None),
            Some(Data::Set(s)) => Ok(Some(s)),
            Some(_) => Err(wrong_type()),
        }
    }

    fn hget(&self, k: &[u8], f: &[u8]) -> Result<Option<Vec<u8>>, Reply> {
        Ok(self.hash(k)?.and_then(|h| h.get(f).cloned()))
    }

    fn hdel(&mut self, k: &[u8], f: &[u8]) -> Result<bool, Reply> {
        let removed = match self.map.get_mut(k).map(|e| &mut e.data) {
            None => false,
            Some(Data::Hash(h)) => h.remove(f).is_some(),
            Some(_) => return Err(wrong_type()),
        };
        if matches!(self.map.get(k).map(|e| &e.data), Some(Data::Hash(h)) if h.is_empty()) {
            self.map.remove(k);
        }
        Ok(removed)
    }

    fn hincrby(&mut self, k: &[u8], f: &[u8], by: i64) -> Result<i64, Reply> {
        let h = self.hash_mut(k)?;
        let cur = match h.get(f) {
            Some(v) => {
                int_arg(v).ok_or_else(|| Reply::Err("ERR hash value is not an integer".into()))?
            }
            None => 0,
        };
        let n = cur + by;
        h.insert(f.to_vec(), n.to_string().into_bytes());
        Ok(n)
    }

    fn incr(&mut self, k: &[u8]) -> Result<i64, Reply> {
        let cur = match self.get_str(k)? {
            Some(v) => {
                int_arg(&v).ok_or_else(|| Reply::Err("ERR value is not an integer".into()))?
            }
            None => 0,
        };
        let n = cur + 1;
        // INCR keeps an existing TTL; registry keys never have one.
        let expires = self.map.get(k).and_then(|e| e.expires);
        self.map.insert(
            k.to_vec(),
            Entry {
                data: Data::Str(n.to_string().into_bytes()),
                expires,
            },
        );
        Ok(n)
    }

    fn sadd(&mut self, k: &[u8], m: &[u8]) -> Result<bool, Reply> {
        let e = self.map.entry(k.to_vec()).or_insert_with(|| Entry {
            data: Data::Set(HashSet::new()),
            expires: None,
        });
        match &mut e.data {
            Data::Set(s) => Ok(s.insert(m.to_vec())),
            _ => Err(wrong_type()),
        }
    }

    fn command(&mut self, cmd: &str, a: &[Vec<u8>]) -> Reply {
        let arity = |n: usize| a.len() == n;
        let res: Result<Reply, Reply> = (|| match cmd {
            "GET" if arity(1) => Ok(self.get_str(&a[0])?.map_or(Reply::Nil, Reply::Bulk)),
            "SET" if a.len() >= 2 => {
                let (mut nx, mut px) = (false, None);
                let mut i = 2;
                while i < a.len() {
                    match upper(&a[i]).as_str() {
                        "NX" => nx = true,
                        "PX" | "EX" => {
                            let mult = if upper(&a[i]) == "EX" { 1000 } else { 1 };
                            let v = a
                                .get(i + 1)
                                .and_then(|v| int_arg(v))
                                .filter(|v| *v > 0)
                                .ok_or_else(|| Reply::Err("ERR invalid expire time".into()))?;
                            px = Some(v as u64 * mult);
                            i += 1;
                        }
                        _ => return Err(Reply::Err("ERR syntax error".into())),
                    }
                    i += 1;
                }
                if nx && self.map.contains_key(&a[0]) {
                    return Ok(Reply::Nil);
                }
                self.set_str(&a[0], a[1].clone(), px);
                Ok(Reply::Ok)
            }
            "MGET" if !a.is_empty() => {
                let mut out = Vec::with_capacity(a.len());
                for k in a {
                    // A key of another type reads as nil, as in Redis.
                    out.push(
                        self.get_str(k)
                            .ok()
                            .flatten()
                            .map_or(Reply::Nil, Reply::Bulk),
                    );
                }
                Ok(Reply::Array(out))
            }
            "DEL" if !a.is_empty() => Ok(Reply::Int(
                a.iter().filter(|k| self.map.remove(*k).is_some()).count() as i64,
            )),
            "HGET" if arity(2) => Ok(self.hget(&a[0], &a[1])?.map_or(Reply::Nil, Reply::Bulk)),
            "HSET" if arity(3) => {
                let new = self.hash_mut(&a[0])?.insert(a[1].clone(), a[2].clone());
                Ok(Reply::Int(i64::from(new.is_none())))
            }
            "HGETALL" if arity(1) => Ok(Reply::Array(
                self.hash(&a[0])?
                    .map(|h| {
                        h.iter()
                            .flat_map(|(f, v)| [Reply::Bulk(f.clone()), Reply::Bulk(v.clone())])
                            .collect()
                    })
                    .unwrap_or_default(),
            )),
            "INCR" if arity(1) => Ok(Reply::Int(self.incr(&a[0])?)),
            "HDEL" if arity(2) => Ok(Reply::Int(i64::from(self.hdel(&a[0], &a[1])?))),
            "HLEN" if arity(1) => Ok(Reply::Int(self.hash(&a[0])?.map_or(0, |h| h.len() as i64))),
            "HINCRBY" if arity(3) => {
                let by = int_arg(&a[2]).ok_or_else(|| Reply::Err("ERR not an integer".into()))?;
                Ok(Reply::Int(self.hincrby(&a[0], &a[1], by)?))
            }
            "SADD" if a.len() >= 2 => {
                let mut added = 0i64;
                for member in &a[1..] {
                    if self.sadd(&a[0], member)? {
                        added += 1;
                    }
                }
                Ok(Reply::Int(added))
            }
            "SMEMBERS" if arity(1) => Ok(Reply::Array(
                self.set(&a[0])?
                    .map(|s| s.iter().cloned().map(Reply::Bulk).collect())
                    .unwrap_or_default(),
            )),
            "SREM" if a.len() >= 2 => {
                let mut removed = 0i64;
                if let Some(e) = self.map.get_mut(&a[0]) {
                    match &mut e.data {
                        Data::Set(s) => {
                            for member in &a[1..] {
                                if s.remove(member) {
                                    removed += 1;
                                }
                            }
                        }
                        _ => return Err(wrong_type()),
                    }
                }
                Ok(Reply::Int(removed))
            }
            "CLIENT" if arity(1) && upper(&a[0]) == "LIST" => {
                Ok(Reply::Bulk(b"id=1 addr=127.0.0.1:1\n".to_vec()))
            }
            "ZADD" if a.len() >= 3 && a.len() % 2 == 1 => {
                let mut added = 0i64;
                let e = self.map.entry(a[0].clone()).or_insert_with(|| Entry {
                    data: Data::ZSet(HashMap::new()),
                    expires: None,
                });
                match &mut e.data {
                    Data::ZSet(z) => {
                        for [score_b, member] in a[1..].as_chunks::<2>().0 {
                            let score = int_arg(score_b).ok_or_else(|| {
                                Reply::Err("ERR value is not a valid float".into())
                            })?;
                            if z.insert(member.clone(), score).is_none() {
                                added += 1;
                            }
                        }
                    }
                    _ => return Err(wrong_type()),
                }
                Ok(Reply::Int(added))
            }
            "ZRANGE" if arity(3) => {
                let mut members: Vec<(i64, Vec<u8>)> = match self.map.get(&a[0]) {
                    None => Vec::new(),
                    Some(e) => match &e.data {
                        Data::ZSet(z) => z.iter().map(|(m, s)| (*s, m.clone())).collect(),
                        _ => return Err(wrong_type()),
                    },
                };
                members.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
                Ok(Reply::Array(
                    members.into_iter().map(|(_, m)| Reply::Bulk(m)).collect(),
                ))
            }
            "ZREM" if a.len() >= 2 => {
                let mut removed = 0i64;
                if let Some(e) = self.map.get_mut(&a[0]) {
                    match &mut e.data {
                        Data::ZSet(z) => {
                            for m in &a[1..] {
                                if z.remove(m).is_some() {
                                    removed += 1;
                                }
                            }
                            if z.is_empty() {
                                self.map.remove(&a[0]);
                            }
                        }
                        _ => return Err(wrong_type()),
                    }
                }
                Ok(Reply::Int(removed))
            }
            "PERSIST" if arity(1) => {
                if let Some(e) = self.map.get_mut(&a[0]) {
                    let had = e.expires.take().is_some();
                    Ok(Reply::Int(i64::from(had)))
                } else {
                    Ok(Reply::Int(0))
                }
            }
            "SISMEMBER" if arity(2) => Ok(Reply::Int(i64::from(
                self.set(&a[0])?.is_some_and(|s| s.contains(&a[1])),
            ))),
            "SCARD" if arity(1) => Ok(Reply::Int(self.set(&a[0])?.map_or(0, |s| s.len() as i64))),
            "PTTL" if arity(1) => match self.map.get(&a[0]) {
                None => Ok(Reply::Int(-2)),
                Some(e) => match e.expires {
                    None => Ok(Reply::Int(-1)),
                    Some(exp) => Ok(Reply::Int(
                        exp.saturating_duration_since(Instant::now()).as_millis() as i64,
                    )),
                },
            },
            "PEXPIRE" if arity(2) => {
                let ms = int_arg(&a[1])
                    .filter(|v| *v > 0)
                    .ok_or_else(|| Reply::Err("ERR invalid expire time".into()))?
                    as u64;
                if let Some(e) = self.map.get_mut(&a[0]) {
                    e.expires = Some(Instant::now() + Duration::from_millis(ms));
                    Ok(Reply::Int(1))
                } else {
                    Ok(Reply::Int(0))
                }
            }
            "SCAN" if !a.is_empty() => {
                let cursor = int_arg(&a[0])
                    .filter(|v| *v >= 0)
                    .ok_or_else(|| Reply::Err("ERR invalid cursor".into()))?
                    as usize;
                let mut pattern: Option<&[u8]> = None;
                let mut count: usize = 10;
                let mut i = 1;
                while i < a.len() {
                    match upper(&a[i]).as_str() {
                        "MATCH" => {
                            pattern = a.get(i + 1).map(Vec::as_slice);
                            i += 2;
                        }
                        "COUNT" => {
                            count = a
                                .get(i + 1)
                                .and_then(|v| int_arg(v))
                                .filter(|v| *v > 0)
                                .ok_or_else(|| Reply::Err("ERR syntax error".into()))?
                                as usize;
                            i += 2;
                        }
                        _ => return Err(Reply::Err("ERR syntax error".into())),
                    }
                }
                let now = Instant::now();
                let mut matched: Vec<Vec<u8>> = self
                    .map
                    .iter()
                    .filter(|(_, e)| e.expires.is_none_or(|exp| exp > now))
                    .map(|(k, _)| k.clone())
                    .filter(|k| pattern.is_none_or(|p| glob_match(p, k)))
                    .collect();
                matched.sort();
                let start = cursor.min(matched.len());
                let end = (start + count).min(matched.len());
                let next_cursor = if end >= matched.len() { 0 } else { end };
                let batch = matched[start..end]
                    .iter()
                    .cloned()
                    .map(Reply::Bulk)
                    .collect();
                Ok(Reply::Array(vec![
                    Reply::Bulk(next_cursor.to_string().into_bytes()),
                    Reply::Array(batch),
                ]))
            }
            _ => Err(Reply::Err(format!("ERR mock: unsupported command '{cmd}'"))),
        })();
        res.unwrap_or_else(|e| e)
    }
}

/// Simple Redis `SCAN MATCH` glob matcher supporting `*`, `?`, and `\` escapes.
fn glob_match(pat: &[u8], text: &[u8]) -> bool {
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_p, mut star_t) = (None, 0usize);
    while ti < text.len() {
        if pi < pat.len() && pat[pi] == b'\\' && pi + 1 < pat.len() {
            if pat[pi + 1] == text[ti] {
                pi += 2;
                ti += 1;
                continue;
            }
        } else if pi < pat.len() && (pat[pi] == b'?' || pat[pi] == text[ti]) {
            pi += 1;
            ti += 1;
            continue;
        } else if pi < pat.len() && pat[pi] == b'*' {
            star_p = Some(pi);
            pi += 1;
            star_t = ti;
            continue;
        }
        if let Some(sp) = star_p {
            pi = sp + 1;
            star_t += 1;
            ti = star_t;
        } else {
            return false;
        }
    }
    while pi < pat.len() && pat[pi] == b'*' {
        pi += 1;
    }
    pi == pat.len()
}

/// `pool` of a stored cell entry, mirroring `pcall(cjson.decode, cur).pool`.
fn stored_pool(raw: &[u8]) -> Option<String> {
    let v: serde_json::Value = serde_json::from_slice(raw).ok()?;
    v.as_object()?.get("pool")?.as_str().map(str::to_string)
}

/// Native emulation of the Lua scripts, step for step.
fn run_script(db: &mut Db, kind: ScriptKind, keys: &[Vec<u8>], argv: &[Vec<u8>]) -> Reply {
    let res: Result<Reply, Reply> = (|| {
        let bad = || Reply::Err("ERR mock: bad script arguments".into());
        let k = |i: usize| keys.get(i).ok_or_else(bad);
        let a = |i: usize| argv.get(i).ok_or_else(bad);
        let num =
            |i: usize| -> Result<i64, Reply> { a(i).and_then(|v| int_arg(v).ok_or_else(bad)) };
        match kind {
            ScriptKind::IdemStore => {
                if let (Some(rev), Some(marker)) = (keys.get(4), argv.get(10)) {
                    if !marker.is_empty() && db.set(rev)?.is_some_and(|s| s.contains(marker)) {
                        return Ok(Reply::Array(vec![Reply::Int(4)]));
                    }
                }
                check_index_types_mock(db, keys.get(5), keys.get(7), keys.get(6))?;
                if let Some(cur) = db.get_str(k(0)?)? {
                    return Ok(Reply::Array(vec![Reply::Int(1), Reply::Bulk(cur)]));
                }
                let can_create = argv.get(13).is_some_and(|v| v.as_slice() == b"1");
                let rstate = keys.get(6).map_or(-1, |rk| root_state_mock(db, rk));
                if keys.get(6).is_some_and(|rk| !rk.is_empty()) && rstate == -2 && !can_create {
                    return Ok(Reply::Array(vec![Reply::Int(5)]));
                }
                let rem = if rstate > 0 {
                    Some(rstate as u64)
                } else {
                    None
                };
                let ends = a(8)?.as_slice() == b"1";
                let sets =
                    a(4)?.as_slice() == b"1" && !a(7)?.is_empty() && a(7)?.as_slice() != b"-";
                if ends || sets {
                    if let Some(t) = db.get_str(k(3)?)? {
                        return Ok(Reply::Array(vec![Reply::Int(3), Reply::Bulk(t)]));
                    }
                }
                if rem.is_some() && sets {
                    return Ok(Reply::Array(vec![Reply::Int(5)]));
                }
                let entry_ttl = clamp_ttl_mock(Some(num(2)? as u64), rem);
                if a(4)?.as_slice() == b"1" {
                    let seq = num(3)?;
                    let mut cur = db.get_str(k(1)?)?.and_then(|v| int_arg(&v)).unwrap_or(-1);
                    if let Some(p) = db.get_str(k(2)?)?.filter(|p| p.len() >= 5) {
                        cur = cur.max(i64::from(u32::from_le_bytes([p[1], p[2], p[3], p[4]])));
                    }
                    if cur >= seq {
                        return Ok(Reply::Array(vec![Reply::Int(2)]));
                    }
                    let next_hwm = num(6)?.max(seq);
                    let mut v = a(0)?.clone();
                    v.extend_from_slice(a(1)?);
                    let hwm_ttl = clamp_ttl_mock(Some(num(5)? as u64), rem);
                    let is_root = argv
                        .get(12)
                        .is_none_or(|v| v.is_empty() || v.as_slice() == b"1");
                    if let (Some(_sr), Some(_rk), Some(root_hex)) =
                        (keys.get(5), keys.get(6), argv.get(11))
                    {
                        if !root_hex.is_empty() {
                            let pfx = argv.get(14).map(Vec::as_slice).unwrap_or(b"");
                            check_scope_owner_before_write_mock(db, pfx, root_hex, k(0)?)?;
                        }
                    }
                    if ends && is_root && rstate == -1 {
                        if let (Some(sr), Some(rk), Some(root_hex)) =
                            (keys.get(5), keys.get(6), argv.get(11))
                        {
                            if !root_hex.is_empty() {
                                let pfx = argv.get(14).map(Vec::as_slice).unwrap_or(b"");
                                validate_root_members_mock(db, sr, rk, pfx, root_hex)?;
                            }
                        }
                    }
                    db.set_str(k(0)?, v, entry_ttl);
                    db.set_str(k(1)?, next_hwm.to_string().into_bytes(), hwm_ttl);
                    let position = a(7)?;
                    if position.as_slice() == b"-" {
                        db.map.remove(k(2)?);
                    } else if !position.is_empty() {
                        db.set_str(k(2)?, position.clone(), None);
                    }
                    if ends {
                        let desired = if is_root { Some(num(9)? as u64) } else { None };
                        db.set_str(k(3)?, a(1)?.clone(), clamp_ttl_mock(desired, rem));
                    }
                    if let (Some(sr), Some(rk), Some(root_hex)) =
                        (keys.get(5), keys.get(6), argv.get(11))
                    {
                        if !root_hex.is_empty() {
                            let so = keys.get(7).map(Vec::as_slice);
                            let pfx = argv.get(14).map(Vec::as_slice).unwrap_or(b"");
                            db.sadd(rk, k(0)?)?;
                            db.sadd(rk, k(1)?)?;
                            if !position.is_empty() && position.as_slice() != b"-" {
                                db.sadd(rk, k(2)?)?;
                            }
                            if ends {
                                db.sadd(rk, k(3)?)?;
                            }
                            record_scope_owner_mock(db, pfx, rk, root_hex, k(0)?, rem)?;
                            if ends && is_root {
                                let ttl = num(9)? as u64;
                                close_root_index_mock(db, sr, so, rk, root_hex, ttl, pfx)?;
                            } else {
                                index_open_or_closed_mock(db, sr, so, rk, root_hex, rem)?;
                            }
                        }
                    }
                    return Ok(Reply::Array(vec![Reply::Int(0)]));
                }
                if let (Some(sr), Some(rk), Some(root_hex)) =
                    (keys.get(5), keys.get(6), argv.get(11))
                {
                    if !root_hex.is_empty() {
                        let so = keys.get(7).map(Vec::as_slice);
                        let mut v = Vec::with_capacity(
                            scripts::REQUEST_ID_OWNER_TAG.len()
                                + a(0)?.len()
                                + root_hex.len()
                                + a(1)?.len(),
                        );
                        v.extend_from_slice(scripts::REQUEST_ID_OWNER_TAG);
                        v.extend_from_slice(a(0)?);
                        v.extend_from_slice(root_hex);
                        v.extend_from_slice(a(1)?);
                        db.set_str(k(0)?, v, entry_ttl);
                        db.sadd(rk, k(0)?)?;
                        index_open_or_closed_mock(db, sr, so, rk, root_hex, rem)?;
                        return Ok(Reply::Array(vec![Reply::Int(0)]));
                    }
                }
                let mut v = a(0)?.clone();
                v.extend_from_slice(a(1)?);
                db.set_str(k(0)?, v, entry_ttl);
                Ok(Reply::Array(vec![Reply::Int(0)]))
            }
            ScriptKind::TerminalClaim => {
                if let (Some(rev), Some(marker)) = (keys.get(2), argv.get(2)) {
                    if !marker.is_empty() && db.set(rev)?.is_some_and(|s| s.contains(marker)) {
                        return Ok(Reply::Nil);
                    }
                }
                check_index_types_mock(db, keys.get(3), keys.get(5), keys.get(4))?;
                let rstate = keys.get(4).map_or(-1, |rk| root_state_mock(db, rk));
                let rem = if rstate > 0 {
                    Some(rstate as u64)
                } else {
                    None
                };
                let is_root = argv
                    .get(4)
                    .is_none_or(|v| v.is_empty() || v.as_slice() == b"1");
                let term_ttl = num(1)? as u64;
                if let Some(cur) = db.get_str(k(0)?)? {
                    if let (Some(cm_key), Some(cm_val)) = (keys.get(6), argv.get(6)) {
                        if !cm_key.is_empty() && !cm_val.is_empty() && rstate != -2 {
                            if is_root && rstate == -1 {
                                if let (Some(sr), Some(rk), Some(root_hex)) =
                                    (keys.get(3), keys.get(4), argv.get(3))
                                {
                                    if !root_hex.is_empty() {
                                        let pfx = argv.get(5).map(Vec::as_slice).unwrap_or(b"");
                                        validate_root_members_mock(db, sr, rk, pfx, root_hex)?;
                                    }
                                }
                            }
                            if db.get_str(cm_key)?.is_none() {
                                let meta_ttl = clamp_ttl_mock(Some(term_ttl), rem);
                                if meta_ttl.is_some_and(|t| t > 0) {
                                    db.set_str(cm_key, cm_val.clone(), meta_ttl);
                                    if let Some(rk) = keys.get(4).filter(|rk| !rk.is_empty()) {
                                        db.sadd(rk, cm_key)?;
                                    }
                                }
                            }
                            if is_root {
                                if let (Some(sr), Some(rk), Some(root_hex)) =
                                    (keys.get(3), keys.get(4), argv.get(3))
                                {
                                    if !root_hex.is_empty() {
                                        let so = keys.get(5).map(Vec::as_slice);
                                        let pfx = argv.get(5).map(Vec::as_slice).unwrap_or(b"");
                                        close_root_index_mock(
                                            db, sr, so, rk, root_hex, term_ttl, pfx,
                                        )?;
                                    }
                                }
                            }
                        }
                    }
                    return Ok(Reply::Bulk(cur));
                }
                if keys.get(4).is_some_and(|rk| !rk.is_empty()) && rstate == -2 {
                    return Ok(Reply::Nil);
                }
                if let (Some(_sr), Some(_rk), Some(root_hex)) =
                    (keys.get(3), keys.get(4), argv.get(3))
                {
                    if !root_hex.is_empty() {
                        let pfx = argv.get(5).map(Vec::as_slice).unwrap_or(b"");
                        check_scope_owner_before_write_mock(db, pfx, root_hex, k(0)?)?;
                    }
                }
                if is_root && rstate == -1 {
                    if let (Some(sr), Some(rk), Some(root_hex)) =
                        (keys.get(3), keys.get(4), argv.get(3))
                    {
                        if !root_hex.is_empty() {
                            let pfx = argv.get(5).map(Vec::as_slice).unwrap_or(b"");
                            validate_root_members_mock(db, sr, rk, pfx, root_hex)?;
                        }
                    }
                }
                let cur_meta = if let (Some(cm_key), Some(cm_val)) = (keys.get(6), argv.get(6)) {
                    if !cm_key.is_empty() && !cm_val.is_empty() {
                        Some((cm_key, cm_val, db.get_str(cm_key)?))
                    } else {
                        None
                    }
                } else {
                    None
                };
                let desired = if is_root { Some(term_ttl) } else { None };
                db.set_str(k(0)?, a(0)?.clone(), clamp_ttl_mock(desired, rem));
                db.map.remove(k(1)?);
                if let Some((cm_key, cm_val, None)) = cur_meta {
                    let meta_ttl = clamp_ttl_mock(Some(term_ttl), rem);
                    if meta_ttl.is_some_and(|t| t > 0) {
                        db.set_str(cm_key, cm_val.clone(), meta_ttl);
                        if let Some(rk) = keys.get(4).filter(|rk| !rk.is_empty()) {
                            db.sadd(rk, cm_key)?;
                        }
                    }
                }
                if let (Some(sr), Some(rk), Some(root_hex)) =
                    (keys.get(3), keys.get(4), argv.get(3))
                {
                    if !root_hex.is_empty() {
                        let so = keys.get(5).map(Vec::as_slice);
                        let pfx = argv.get(5).map(Vec::as_slice).unwrap_or(b"");
                        db.sadd(rk, k(0)?)?;
                        record_scope_owner_mock(db, pfx, rk, root_hex, k(0)?, rem)?;
                        if is_root {
                            close_root_index_mock(db, sr, so, rk, root_hex, term_ttl, pfx)?;
                        } else {
                            index_open_or_closed_mock(db, sr, so, rk, root_hex, rem)?;
                        }
                    }
                }
                Ok(Reply::Bulk(a(0)?.clone()))
            }
            ScriptKind::HeadWrite => {
                if let (Some(rev), Some(marker)) = (keys.get(1), argv.get(3)) {
                    if !marker.is_empty() && db.set(rev)?.is_some_and(|s| s.contains(marker)) {
                        return Ok(Reply::Int(0));
                    }
                }
                check_index_types_mock(db, keys.get(2), keys.get(4), keys.get(3))?;
                let rstate = keys.get(3).map_or(-1, |rk| root_state_mock(db, rk));
                if rstate > 0 {
                    return Ok(Reply::Int(0));
                }
                let how = a(0)?.as_slice();
                if keys.get(3).is_some_and(|rk| !rk.is_empty()) && rstate == -2 && how != b"create"
                {
                    return Ok(Reply::Int(0));
                }
                let rem = None;
                let cur = db.get_str(k(0)?)?;
                let mut since = cur
                    .as_deref()
                    .and_then(|v| v.split(|b| *b == b'|').next())
                    .map_or(b"0".to_vec(), <[u8]>::to_vec);
                let mut token = a(1)?.clone();
                let kept = int_arg(&since).ok_or_else(bad)?;
                if how == b"create" || how == b"note" {
                    if kept > num(2)? {
                        return Ok(Reply::Int(0));
                    }
                } else {
                    if kept >= num(2)? || (how == b"raise" && cur.is_none()) {
                        return Ok(Reply::Int(0));
                    }
                    if how == b"raise" {
                        let cur = cur.as_deref().unwrap_or_default();
                        token = cur[since.len() + 1..].to_vec();
                    }
                    since = a(2)?.clone();
                }
                if let (Some(_sr), Some(_rk), Some(root_hex)) =
                    (keys.get(2), keys.get(3), argv.get(4))
                {
                    if !root_hex.is_empty() {
                        let pfx = argv.get(5).map(Vec::as_slice).unwrap_or(b"");
                        check_scope_owner_before_write_mock(db, pfx, root_hex, k(0)?)?;
                    }
                }
                since.push(b'|');
                since.extend_from_slice(&token);
                db.set_str(k(0)?, since, None);
                if let (Some(sr), Some(rk), Some(root_hex)) =
                    (keys.get(2), keys.get(3), argv.get(4))
                {
                    if !root_hex.is_empty() {
                        let so = keys.get(4).map(Vec::as_slice);
                        let pfx = argv.get(5).map(Vec::as_slice).unwrap_or(b"");
                        db.sadd(rk, k(0)?)?;
                        record_scope_owner_mock(db, pfx, rk, root_hex, k(0)?, rem)?;
                        index_open_or_closed_mock(db, sr, so, rk, root_hex, rem)?;
                        if how == b"create" {
                            prune_seat_runs_mock(db, sr, pfx);
                        }
                    }
                }
                Ok(Reply::Int(1))
            }
            ScriptKind::HeadAndTerminal => {
                let h = match db.get_str(k(0)?)? {
                    Some(v) => Reply::Bulk(v),
                    None => Reply::Nil,
                };
                let t = match db.get_str(k(1)?)? {
                    Some(v) => Reply::Bulk(v),
                    None => Reply::Nil,
                };
                Ok(Reply::Array(vec![h, t]))
            }
            ScriptKind::RootClose => {
                if let (Some(rev), Some(marker)) = (keys.get(1), argv.first()) {
                    if !marker.is_empty() && db.set(rev)?.is_some_and(|s| s.contains(marker)) {
                        return Ok(Reply::Int(0));
                    }
                }
                check_index_types_mock(db, keys.get(2), keys.get(4), keys.get(3))?;
                if let (Some(sr), Some(rk), Some(root_hex)) =
                    (keys.get(2), keys.get(3), argv.get(1))
                {
                    if !root_hex.is_empty() {
                        let rstate = root_state_mock(db, rk);
                        if rstate == -2 {
                            return Ok(Reply::Int(1));
                        }
                        let so = keys.get(4).map(Vec::as_slice);
                        let ttl = num(2)? as u64;
                        let pfx = argv.get(3).map(Vec::as_slice).unwrap_or(b"");
                        if rstate == -1 {
                            validate_root_members_mock(db, sr, rk, pfx, root_hex)?;
                        }
                        if let (Some(cm_key), Some(cm_val)) = (keys.get(5), argv.get(4)) {
                            if !cm_key.is_empty()
                                && !cm_val.is_empty()
                                && db.get_str(cm_key)?.is_none()
                            {
                                let rem = (rstate > 0).then_some(rstate as u64);
                                let meta_ttl = clamp_ttl_mock(Some(ttl), rem);
                                if meta_ttl.is_some_and(|t| t > 0) {
                                    db.set_str(cm_key, cm_val.clone(), meta_ttl);
                                    db.sadd(rk, cm_key)?;
                                }
                            }
                        }
                        close_root_index_mock(db, sr, so, rk, root_hex, ttl, pfx)?;
                    }
                }
                Ok(Reply::Int(1))
            }
            ScriptKind::EraseChunk => {
                let seat_runs = k(0)?;
                let root_keys = k(1)?;
                let root_hex = a(0)?;
                let prefix = argv.get(1).map(Vec::as_slice).unwrap_or(b"");
                let mode = argv.get(2).map(Vec::as_slice).unwrap_or(b"members");
                let pfx_str = std::str::from_utf8(prefix).unwrap_or("");
                let ow_pfx = format!("{pfx_str}:scope_owner:");
                let mut actions: Vec<bool> = Vec::with_capacity(keys.len().saturating_sub(2));
                if mode == b"owners" {
                    for key in keys.iter().skip(2) {
                        let Ok(ms) = std::str::from_utf8(key) else {
                            return Err(Reply::Err("ERR invalid scope_owner key".into()));
                        };
                        if !ms.starts_with(&ow_pfx)
                            || crate::valid_run_member_scope(pfx_str, ms).is_none()
                        {
                            return Err(Reply::Err("ERR invalid scope_owner key".into()));
                        }
                        let ow = db.get_str(key)?;
                        if let Some(ref cur) = ow {
                            if cur.as_slice() != root_hex.as_slice() {
                                return Err(Reply::Err(
                                    "ERR scope_owner belongs to another root".into(),
                                ));
                            }
                        }
                        actions.push(ow.is_some());
                    }
                } else {
                    for key in keys.iter().skip(2) {
                        let own =
                            classify_member_for_root_mock(db, seat_runs, prefix, root_hex, key)?;
                        actions.push(own);
                    }
                }
                let mut deleted = 0i64;
                for (key, own) in keys.iter().skip(2).zip(actions) {
                    if own && db.map.remove(key).is_some() {
                        deleted += 1;
                    }
                    let mut remove_empty_set = false;
                    if let Some(e) = db.map.get_mut(root_keys) {
                        if let Data::Set(s) = &mut e.data {
                            s.remove(key);
                            remove_empty_set = s.is_empty();
                        }
                    }
                    if remove_empty_set {
                        db.map.remove(root_keys);
                    }
                }
                Ok(Reply::Int(deleted))
            }
            ScriptKind::EraseRoot => {
                let seat_runs = k(0)?;
                let root_hex = a(0)?;
                let prefix = argv.get(1).map(Vec::as_slice).unwrap_or(b"");
                let mut actions: Vec<bool> = Vec::with_capacity(keys.len().saturating_sub(3));
                for key in keys.iter().skip(3) {
                    let own = classify_member_for_root_mock(db, seat_runs, prefix, root_hex, key)?;
                    actions.push(own);
                }
                let mut deleted = i64::from(db.map.remove(k(2)?).is_some());
                for (key, own) in keys.iter().skip(3).zip(actions) {
                    if own && db.map.remove(key).is_some() {
                        deleted += 1;
                    }
                }
                for idx_key in [k(0)?, k(1)?] {
                    let empty = if let Some(e) = db.map.get_mut(idx_key) {
                        if let Data::Set(s) = &mut e.data {
                            s.remove(root_hex);
                            s.is_empty()
                        } else {
                            false
                        }
                    } else {
                        false
                    };
                    if empty {
                        db.map.remove(idx_key);
                    }
                }
                Ok(Reply::Int(deleted))
            }
            ScriptKind::ContinueCommit => {
                let marker = a(0)?;
                if !marker.is_empty() && db.set(k(0)?)?.is_some_and(|s| s.contains(marker)) {
                    return Ok(Reply::Array(vec![Reply::Int(1)]));
                }
                check_index_types_mock(db, keys.get(1), keys.get(3), keys.get(2))?;
                let rstate = root_state_mock(db, k(2)?);
                if rstate != -1 {
                    return Ok(Reply::Array(vec![Reply::Int(2)]));
                }
                let root_hex = a(1)?;
                let since_ms = num(2)?;
                let has_pos = a(3)?.as_slice() == b"1";
                let n_renews = usize::try_from(num(4)?).map_err(|_| bad())?;
                let n_raises = usize::try_from(num(5)?).map_err(|_| bad())?;
                let pfx = a(6)?;
                let renew_key_start = if has_pos { 8 } else { 4 };
                let raise_key_start = renew_key_start + n_renews;
                let renew_tok_start = if has_pos { 12 } else { 7 };
                let raise_since_start = renew_tok_start + n_renews;

                let mut pos_next_hwm = 0i64;
                if has_pos {
                    check_scope_owner_before_write_mock(db, pfx, root_hex, k(4)?)?;
                    if db.get_str(k(4)?)?.is_some() {
                        return Ok(Reply::Array(vec![Reply::Int(4)]));
                    }
                    if db.get_str(k(7)?)?.is_some() {
                        return Ok(Reply::Array(vec![Reply::Int(2)]));
                    }
                    let seq = num(9)?;
                    let mut cur = db.get_str(k(5)?)?.and_then(|v| int_arg(&v)).unwrap_or(-1);
                    if let Some(p) = db.get_str(k(6)?)?.filter(|p| p.len() >= 5) {
                        cur = cur.max(i64::from(u32::from_le_bytes([p[1], p[2], p[3], p[4]])));
                    }
                    if cur >= seq {
                        return Ok(Reply::Array(vec![Reply::Int(4)]));
                    }
                    pos_next_hwm = seq;
                }
                for i in 0..n_renews {
                    let hk = k(renew_key_start + i)?;
                    check_scope_owner_before_write_mock(db, pfx, root_hex, hk)?;
                    let cur = db.get_str(hk)?;
                    let kept = cur
                        .as_deref()
                        .and_then(|v| v.split(|b| *b == b'|').next())
                        .and_then(int_arg)
                        .unwrap_or(0);
                    if kept >= since_ms {
                        return Ok(Reply::Array(vec![Reply::Int(3)]));
                    }
                }
                // Read and type-check every raised head before the first write.
                let mut raise_updates: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
                for i in 0..n_raises {
                    let hk = k(raise_key_start + i)?;
                    let target_bytes = a(raise_since_start + i)?;
                    let target_num = int_arg(target_bytes).ok_or_else(bad)?;
                    if let Some(cur) = db.get_str(hk)? {
                        if let Some(sep) = cur.iter().position(|b| *b == b'|') {
                            if let Some(s) = int_arg(&cur[..sep]) {
                                if s < target_num {
                                    let mut val = target_bytes.clone();
                                    val.push(b'|');
                                    val.extend_from_slice(&cur[sep + 1..]);
                                    raise_updates.push((hk.clone(), val));
                                }
                            }
                        }
                    }
                }
                if has_pos {
                    db.set_str(k(4)?, a(7)?.clone(), Some(num(8)? as u64));
                    db.set_str(
                        k(5)?,
                        pos_next_hwm.to_string().into_bytes(),
                        Some(num(10)? as u64),
                    );
                    db.set_str(k(6)?, a(11)?.clone(), None);
                    db.sadd(k(2)?, k(4)?)?;
                    db.sadd(k(2)?, k(5)?)?;
                    db.sadd(k(2)?, k(6)?)?;
                    record_scope_owner_mock(db, pfx, k(2)?, root_hex, k(4)?, None)?;
                }
                for i in 0..n_renews {
                    let hk = k(renew_key_start + i)?;
                    let mut val = a(2)?.clone();
                    val.push(b'|');
                    val.extend_from_slice(a(renew_tok_start + i)?);
                    db.set_str(hk, val, None);
                    db.sadd(k(2)?, hk)?;
                    record_scope_owner_mock(db, pfx, k(2)?, root_hex, hk, None)?;
                }
                for (hk, val) in raise_updates {
                    db.set_str(&hk, val, None);
                }
                index_open_or_closed_mock(
                    db,
                    k(1)?,
                    keys.get(3).map(Vec::as_slice),
                    k(2)?,
                    root_hex,
                    None,
                )?;
                Ok(Reply::Array(vec![Reply::Int(0)]))
            }
            ScriptKind::GithubBind => {
                if let (Some(rev), Some(marker)) = (keys.get(5), argv.get(7)) {
                    if !marker.is_empty() && db.set(rev)?.is_some_and(|s| s.contains(marker)) {
                        return Ok(Reply::Int(0));
                    }
                }
                let exp = num(1)?;
                let ttl = num(2)? as u64;
                let now_score = num(5)?;
                zadd_mock(db, k(4)?, exp, a(6)?, ttl)?;
                zremrange_le_mock(db, k(4)?, now_score)?;
                db.sadd(k(1)?, a(3)?)?;
                if let Some(e) = db.map.get_mut(k(1)?) {
                    e.expires = Some(Instant::now() + Duration::from_millis(ttl));
                }
                zadd_mock(db, k(0)?, exp, a(0)?, ttl)?;
                if db.hget(k(2)?, a(4)?)?.is_some() {
                    db.hash_mut(k(3)?)?.insert(a(4)?.clone(), a(5)?.clone());
                }
                Ok(Reply::Int(1))
            }
            ScriptKind::GithubLinkInstallation => {
                if let (Some(rev), Some(marker)) = (keys.first(), argv.first()) {
                    if !marker.is_empty() && db.set(rev)?.is_some_and(|s| s.contains(marker)) {
                        return Ok(Reply::Int(0));
                    }
                }
                db.sadd(k(1)?, a(1)?)?;
                db.sadd(k(2)?, a(1)?)?;
                db.map.remove(k(3)?);
                for repo in argv.iter().skip(4) {
                    db.sadd(k(3)?, repo)?;
                }
                db.hash_mut(k(4)?)?.insert(a(2)?.clone(), a(3)?.clone());
                Ok(Reply::Int(1))
            }
            ScriptKind::GithubUnbind => {
                let mut n = 0i64;
                if !a(0)?.is_empty() {
                    n = zrem_mock(db, k(0)?, a(0)?)?;
                }
                if let (Some(binds), Some(member)) = (keys.get(2), argv.get(3)) {
                    if !member.is_empty() {
                        let _ = zrem_mock(db, binds, member)?;
                    }
                }
                zremrange_le_mock(db, k(0)?, num(1)?)?;
                if !db.map.contains_key(k(0)?) {
                    if let Some(e) = db.map.get_mut(k(1)?) {
                        if let Data::Set(s) = &mut e.data {
                            s.remove(a(2)?);
                        }
                    }
                }
                Ok(Reply::Int(n))
            }
            ScriptKind::GithubUnbindIfLinked => {
                let Some(v) = db.hget(k(0)?, a(0)?)? else {
                    return Ok(Reply::Int(0));
                };
                let parts: Vec<&[u8]> = v.split(|b| *b == b'|').collect();
                if parts.first().copied() != Some(a(1)?.as_slice()) {
                    return Ok(Reply::Int(0));
                }
                let at_ms = std::str::from_utf8(a(2)?)
                    .ok()
                    .and_then(|s| s.parse::<u64>().ok())
                    .ok_or_else(bad)?;
                if at_ms > 0 {
                    if let Some(at_v) = parts
                        .get(2)
                        .and_then(|p| std::str::from_utf8(p).ok())
                        .and_then(|s| s.parse::<u64>().ok())
                    {
                        if at_v > at_ms {
                            return Ok(Reply::Int(0));
                        }
                    }
                }
                let n = zrem_mock(db, k(1)?, a(3)?)?;
                let _ = zrem_mock(db, k(3)?, a(5)?)?;
                if !db.map.contains_key(k(1)?) {
                    if let Some(e) = db.map.get_mut(k(2)?) {
                        if let Data::Set(s) = &mut e.data {
                            s.remove(a(4)?);
                        }
                    }
                }
                Ok(Reply::Int(n))
            }
            ScriptKind::GithubCleanPrevLink => {
                if let Some(v) = db.hget(k(0)?, a(0)?)? {
                    if let Some(cur_seat) = v.split(|b| *b == b'|').next() {
                        if cur_seat == a(1)?.as_slice() {
                            return Ok(Reply::Int(0));
                        }
                    }
                }
                let mut removed = 0i64;
                if let Some(e) = db.map.get_mut(k(1)?) {
                    if let Data::Set(s) = &mut e.data {
                        if s.remove(a(2)?) {
                            removed = 1;
                        }
                    }
                }
                Ok(Reply::Int(removed))
            }
            ScriptKind::GithubUnlinkSeatLink => {
                let cur = db.hget(k(0)?, a(0)?)?;
                let srem = |db: &mut Db, key: &[u8], member: &[u8]| {
                    if let Some(e) = db.map.get_mut(key) {
                        if let Data::Set(s) = &mut e.data {
                            s.remove(member);
                        }
                    }
                };
                let Some(v) = cur else {
                    srem(db, k(4)?, a(2)?);
                    return Ok(Reply::Int(0));
                };
                let parts: Vec<&[u8]> = v.split(|b| *b == b'|').collect();
                if parts.first().copied() != Some(a(1)?.as_slice()) {
                    srem(db, k(4)?, a(2)?);
                    return Ok(Reply::Int(0));
                }
                let at_ms = std::str::from_utf8(a(3)?)
                    .ok()
                    .and_then(|s| s.parse::<u64>().ok())
                    .ok_or_else(bad)?;
                if at_ms > 0 {
                    if let Some(at_v) = parts
                        .get(2)
                        .and_then(|p| std::str::from_utf8(p).ok())
                        .and_then(|s| s.parse::<u64>().ok())
                    {
                        if at_v > at_ms {
                            return Ok(Reply::Int(-1));
                        }
                    }
                }
                db.hdel(k(0)?, a(0)?)?;
                db.hdel(k(1)?, a(0)?)?;
                db.map.remove(k(2)?);
                srem(db, k(3)?, a(2)?);
                srem(db, k(4)?, a(2)?);
                Ok(Reply::Int(1))
            }
            ScriptKind::DeviceRegister => {
                let (active, revoked, dev) = (k(0)?, k(1)?, a(0)?);
                let marker = a(4)?;
                if db.set(revoked)?.is_some_and(|s| s.contains(marker)) {
                    return Ok(Reply::Array(vec![Reply::Int(5)]));
                }
                if db.set(revoked)?.is_some_and(|s| s.contains(dev)) {
                    return Ok(Reply::Array(vec![Reply::Int(2)]));
                }
                if let Some(cur) = db.hget(active, dev)? {
                    return Ok(Reply::Array(vec![Reply::Int(1), Reply::Bulk(cur)]));
                }
                let n_active = db.hash(active)?.map_or(0, |h| h.len()) as i64;
                let n_revoked = db.set(revoked)?.map_or(0, |s| s.len());
                if a(2)?.as_slice() == b"1" && (n_active > 0 || n_revoked > 0) {
                    return Ok(Reply::Array(vec![Reply::Int(3)]));
                }
                if n_active >= num(3)? {
                    return Ok(Reply::Array(vec![Reply::Int(4)]));
                }
                db.hash_mut(active)?.insert(dev.clone(), a(1)?.clone());
                Ok(Reply::Array(vec![Reply::Int(0)]))
            }
            ScriptKind::DeviceRevoke => {
                if db.hdel(k(0)?, a(0)?)? {
                    db.sadd(k(1)?, a(0)?)?;
                    Ok(Reply::Int(1))
                } else {
                    Ok(Reply::Int(0))
                }
            }
            ScriptKind::DeviceErase => {
                let (active, revoked) = (k(0)?, k(1)?);
                let ids: Vec<Vec<u8>> = db
                    .hash(active)?
                    .map(|h| h.keys().cloned().collect())
                    .unwrap_or_default();
                // Check the tombstone key's type before mutating anything.
                db.set(revoked)?;
                for id in &ids {
                    db.sadd(revoked, id)?;
                }
                db.map.remove(active);
                db.sadd(revoked, a(0)?)?;
                let ms = u64::try_from(num(1)?).map_err(|_| bad())?;
                if let Some(e) = db.map.get_mut(revoked) {
                    e.expires = Some(Instant::now() + Duration::from_millis(ms));
                }
                Ok(Reply::Int(ids.len() as i64))
            }
            ScriptKind::PinCas => {
                if let (Some(rev), Some(marker)) = (keys.get(2), argv.get(3)) {
                    if !marker.is_empty() && db.set(rev)?.is_some_and(|s| s.contains(marker)) {
                        return Ok(Reply::Array(vec![Reply::Int(2)]));
                    }
                }
                let (pin, counts) = (k(0)?, k(1)?);
                let cur = db.get_str(pin)?;
                let mismatch = |cur: Option<Vec<u8>>| {
                    let mut v = vec![Reply::Int(1)];
                    v.extend(cur.map(Reply::Bulk));
                    Reply::Array(v)
                };
                if a(0)?.as_slice() == b"1" {
                    if cur.as_deref() != Some(a(1)?.as_slice()) {
                        return Ok(mismatch(cur));
                    }
                } else if cur.is_some() {
                    return Ok(mismatch(cur));
                }
                db.set_str(pin, a(2)?.clone(), None);
                if let Some(prev) = cur {
                    let n = db
                        .hget(counts, &prev)?
                        .and_then(|v| int_arg(&v))
                        .unwrap_or(0);
                    if n > 1 {
                        db.hincrby(counts, &prev, -1)?;
                    } else {
                        db.hdel(counts, &prev)?;
                    }
                }
                db.hincrby(counts, a(2)?, 1)?;
                Ok(Reply::Array(vec![Reply::Int(0)]))
            }
            ScriptKind::PinDelete => {
                let (pin, counts) = (k(0)?, k(1)?);
                let Some(cur) = db.get_str(pin)? else {
                    return Ok(Reply::Int(0));
                };
                db.map.remove(pin);
                let n = db
                    .hget(counts, &cur)?
                    .and_then(|v| int_arg(&v))
                    .unwrap_or(0);
                if n > 1 {
                    db.hincrby(counts, &cur, -1)?;
                } else {
                    db.hdel(counts, &cur)?;
                }
                Ok(Reply::Int(1))
            }
            ScriptKind::CellUpsert | ScriptKind::CellSeed => {
                let (map, ver, id) = (k(0)?, k(1)?, a(0)?);
                if let Some(cur) = db.hget(map, id)? {
                    if stored_pool(&cur).as_deref().map(str::as_bytes) != Some(a(1)?.as_slice()) {
                        return Ok(Reply::Array(vec![Reply::Int(1)]));
                    }
                    if kind == ScriptKind::CellSeed {
                        return Ok(Reply::Array(vec![Reply::Int(2)]));
                    }
                }
                db.hash_mut(map)?.insert(id.clone(), a(2)?.clone());
                let v = db.incr(ver)?;
                Ok(Reply::Array(vec![Reply::Int(0), Reply::Int(v)]))
            }
            ScriptKind::CellSetStatus => {
                let (map, ver, id) = (k(0)?, k(1)?, a(0)?);
                let Some(cur) = db.hget(map, id)? else {
                    return Ok(Reply::Array(vec![Reply::Int(1)]));
                };
                let mut obj = match serde_json::from_slice::<serde_json::Value>(&cur) {
                    Ok(serde_json::Value::Object(o)) => o,
                    _ => return Ok(Reply::Array(vec![Reply::Int(2)])),
                };
                obj.insert(
                    "status".into(),
                    serde_json::Value::String(String::from_utf8_lossy(a(1)?).into_owned()),
                );
                let updated = serde_json::to_vec(&obj).map_err(|_| bad())?;
                db.hash_mut(map)?.insert(id.clone(), updated.clone());
                let v = db.incr(ver)?;
                Ok(Reply::Array(vec![
                    Reply::Int(0),
                    Reply::Int(v),
                    Reply::Bulk(updated),
                ]))
            }
        }
    })();
    res.unwrap_or_else(|e| e)
}

fn check_index_types_mock(
    db: &Db,
    seat_runs: Option<&Vec<u8>>,
    seat_open: Option<&Vec<u8>>,
    root_keys: Option<&Vec<u8>>,
) -> Result<(), Reply> {
    for k in [seat_runs, seat_open, root_keys].into_iter().flatten() {
        if k.is_empty() {
            continue;
        }
        if let Some(e) = db.map.get(k) {
            if !matches!(e.data, Data::Set(_)) {
                return Err(wrong_type());
            }
        }
    }
    Ok(())
}

fn zadd_mock(db: &mut Db, key: &[u8], score: i64, member: &[u8], ttl_ms: u64) -> Result<(), Reply> {
    let e = db.map.entry(key.to_vec()).or_insert_with(|| Entry {
        data: Data::ZSet(HashMap::new()),
        expires: None,
    });
    match &mut e.data {
        Data::ZSet(z) => {
            z.insert(member.to_vec(), score);
            e.expires = Some(Instant::now() + Duration::from_millis(ttl_ms));
            Ok(())
        }
        _ => Err(wrong_type()),
    }
}

fn zrem_mock(db: &mut Db, key: &[u8], member: &[u8]) -> Result<i64, Reply> {
    let Some(e) = db.map.get_mut(key) else {
        return Ok(0);
    };
    let removed = match &mut e.data {
        Data::ZSet(z) => {
            let r = i64::from(z.remove(member).is_some());
            if z.is_empty() {
                db.map.remove(key);
            }
            r
        }
        _ => return Err(wrong_type()),
    };
    Ok(removed)
}

fn zremrange_le_mock(db: &mut Db, key: &[u8], max_score: i64) -> Result<(), Reply> {
    let Some(e) = db.map.get_mut(key) else {
        return Ok(());
    };
    match &mut e.data {
        Data::ZSet(z) => {
            z.retain(|_, s| *s > max_score);
            if z.is_empty() {
                db.map.remove(key);
            }
            Ok(())
        }
        _ => Err(wrong_type()),
    }
}

/// Returns -2 when missing/expired (including < 1ms remaining), -1 when open,
/// or > 0 when closed.
fn root_state_mock(db: &Db, root_keys: &[u8]) -> i64 {
    if root_keys.is_empty() {
        return -1;
    }
    let now = Instant::now();
    let Some(e) = db.map.get(root_keys) else {
        return -2;
    };
    match e.expires {
        None => -1,
        Some(exp) if exp <= now => -2,
        Some(exp) => {
            let ms = exp.saturating_duration_since(now).as_millis() as i64;
            if ms == 0 {
                -2
            } else {
                ms
            }
        }
    }
}

fn clamp_ttl_mock(desired: Option<u64>, rem: Option<u64>) -> Option<u64> {
    match (desired, rem) {
        (_, None) => desired,
        (None, Some(r)) => Some(r),
        (Some(d), Some(r)) => Some(d.min(r)),
    }
}

fn index_open_or_closed_mock(
    db: &mut Db,
    seat_runs: &[u8],
    seat_open: Option<&[u8]>,
    root_keys: &[u8],
    root_hex: &[u8],
    rem: Option<u64>,
) -> Result<(), Reply> {
    if rem.is_some() {
        return Ok(());
    }
    db.sadd(seat_runs, root_hex)?;
    if let Some(e) = db.map.get_mut(seat_runs) {
        e.expires = None;
    }
    if let Some(e) = db.map.get_mut(root_keys) {
        e.expires = None;
    }
    if let Some(so) = seat_open {
        db.sadd(so, root_hex)?;
        if let Some(e) = db.map.get_mut(so) {
            e.expires = None;
        }
    }
    Ok(())
}

fn prune_seat_runs_mock(db: &mut Db, seat_runs: &[u8], prefix: &[u8]) {
    if seat_runs.is_empty() || prefix.is_empty() {
        return;
    }
    let Ok(pfx_str) = std::str::from_utf8(prefix) else {
        return;
    };
    let sample: Vec<Vec<u8>> = match db.map.get(seat_runs).map(|e| &e.data) {
        Some(Data::Set(s)) => s.iter().take(20).cloned().collect(),
        _ => return,
    };
    let mut dead = Vec::new();
    for rh in sample {
        let rk = format!("{pfx_str}:root_keys:{}", String::from_utf8_lossy(&rh)).into_bytes();
        if root_state_mock(db, &rk) == -2 {
            dead.push(rh);
        }
    }
    if !dead.is_empty() {
        if let Some(e) = db.map.get_mut(seat_runs) {
            if let Data::Set(s) = &mut e.data {
                for rh in dead {
                    s.remove(&rh);
                }
            }
        }
    }
}

fn is_request_id_idem_mock(prefix: &str, key: &str) -> bool {
    if prefix.is_empty() {
        return false;
    }
    let Some(rest) = key
        .strip_prefix(prefix)
        .and_then(|r| r.strip_prefix(":idem:"))
    else {
        return false;
    };
    let Some((scope_part, tail)) = rest.split_once(':') else {
        return false;
    };
    let Some(inner) = scope_part
        .strip_prefix('{')
        .and_then(|s| s.strip_suffix('}'))
    else {
        return false;
    };
    if inner.len() != 32
        || !inner
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return false;
    }
    let Some((op, seq)) = tail.split_once(':') else {
        return false;
    };
    matches!(op, "start" | "next" | "respond" | "cancel") && seq == "0"
}

/// Returns `Ok(true)` if `key` belongs to `root_hex` (expire/delete),
/// `Ok(false)` if it is a request-id entry that expired or was reused by
/// another root of the same seat (skip), or `Err(...)` (503).
fn classify_member_for_root_mock(
    db: &Db,
    seat_runs: &[u8],
    prefix: &[u8],
    root_hex: &[u8],
    key: &[u8],
) -> Result<bool, Reply> {
    if prefix.is_empty() {
        return Ok(true);
    }
    let pfx_str = std::str::from_utf8(prefix).unwrap_or("");
    let Ok(ms) = std::str::from_utf8(key) else {
        return Err(Reply::Err("ERR foreign member in root_keys".into()));
    };
    let Some(inner) = crate::valid_run_member_scope(pfx_str, ms) else {
        return Err(Reply::Err("ERR foreign member in root_keys".into()));
    };
    if is_request_id_idem_mock(pfx_str, ms) {
        let Some(val) = db.get_str(key)? else {
            return Ok(false);
        };
        let tag = scripts::REQUEST_ID_OWNER_TAG;
        if val.len() < tag.len() + 32 + 32 || !val.starts_with(tag) {
            return Err(Reply::Err("ERR unreadable idem entry".into()));
        }
        let entry_root = &val[tag.len() + 32..tag.len() + 64];
        if !entry_root
            .iter()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err(Reply::Err("ERR unreadable idem entry owner".into()));
        }
        if entry_root == root_hex {
            return Ok(true);
        }
        if !seat_runs.is_empty() && db.set(seat_runs)?.is_some_and(|s| s.contains(entry_root)) {
            return Ok(false);
        }
        return Err(Reply::Err("ERR idem entry belongs to another seat".into()));
    }
    let root_str = std::str::from_utf8(root_hex).unwrap_or("");
    if !root_str.is_empty() && inner != root_str {
        let ow_key = format!("{pfx_str}:scope_owner:{{{inner}}}").into_bytes();
        let ow = db.get_str(&ow_key)?;
        if ow.as_deref() != Some(root_hex) {
            return Err(Reply::Err("ERR member does not belong to this root".into()));
        }
    }
    Ok(true)
}

fn check_scope_owner_before_write_mock(
    db: &Db,
    prefix: &[u8],
    root_hex: &[u8],
    key: &[u8],
) -> Result<(), Reply> {
    if prefix.is_empty() || root_hex.is_empty() {
        return Ok(());
    }
    let pfx_str = std::str::from_utf8(prefix).unwrap_or("");
    let Ok(ms) = std::str::from_utf8(key) else {
        return Ok(());
    };
    let Some(inner) = crate::valid_run_member_scope(pfx_str, ms) else {
        return Ok(());
    };
    let root_str = std::str::from_utf8(root_hex).unwrap_or("");
    if inner != root_str {
        let ow_key = format!("{pfx_str}:scope_owner:{{{inner}}}").into_bytes();
        if let Some(ow) = db.get_str(&ow_key)? {
            if ow.as_slice() != root_hex {
                return Err(Reply::Err("ERR scope owned by another root".into()));
            }
        }
    }
    Ok(())
}

fn record_scope_owner_mock(
    db: &mut Db,
    prefix: &[u8],
    root_keys: &[u8],
    root_hex: &[u8],
    key: &[u8],
    rem: Option<u64>,
) -> Result<(), Reply> {
    if prefix.is_empty() || root_hex.is_empty() || root_keys.is_empty() {
        return Ok(());
    }
    let pfx_str = std::str::from_utf8(prefix).unwrap_or("");
    let Ok(ms) = std::str::from_utf8(key) else {
        return Ok(());
    };
    let Some(inner) = crate::valid_run_member_scope(pfx_str, ms) else {
        return Ok(());
    };
    let root_str = std::str::from_utf8(root_hex).unwrap_or("");
    if inner != root_str {
        let ow_key = format!("{pfx_str}:scope_owner:{{{inner}}}").into_bytes();
        db.set_str(&ow_key, root_hex.to_vec(), rem);
        db.sadd(root_keys, &ow_key)?;
    }
    Ok(())
}

fn validate_root_members_mock(
    db: &Db,
    seat_runs: &[u8],
    root_keys: &[u8],
    prefix: &[u8],
    root_hex: &[u8],
) -> Result<(), Reply> {
    let members: Vec<Vec<u8>> = db
        .set(root_keys)?
        .map(|s| s.iter().cloned().collect())
        .unwrap_or_default();
    for mk in &members {
        if mk.as_slice() != b"__closed" {
            classify_member_for_root_mock(db, seat_runs, prefix, root_hex, mk)?;
        }
    }
    Ok(())
}

fn close_root_index_mock(
    db: &mut Db,
    seat_runs: &[u8],
    seat_open: Option<&[u8]>,
    root_keys: &[u8],
    root_hex: &[u8],
    ttl_ms: u64,
    prefix: &[u8],
) -> Result<(), Reply> {
    let state = root_state_mock(db, root_keys);
    // Absent/expired or already closed: do nothing.
    if state == -2 || state > 0 {
        return Ok(());
    }
    let now = Instant::now();
    let deadline = now + Duration::from_millis(ttl_ms);
    let members: Vec<Vec<u8>> = db
        .set(root_keys)?
        .map(|s| s.iter().cloned().collect())
        .unwrap_or_default();
    let mut actions: Vec<(Vec<u8>, bool)> = Vec::with_capacity(members.len());
    for mk in &members {
        if mk.as_slice() != b"__closed" {
            let own = classify_member_for_root_mock(db, seat_runs, prefix, root_hex, mk)?;
            actions.push((mk.clone(), own));
        }
    }
    let mut remove_from_index = Vec::new();
    for (mk, own) in actions {
        if !own {
            remove_from_index.push(mk);
            continue;
        }
        match db.map.get_mut(&mk) {
            None => remove_from_index.push(mk),
            Some(e) if e.expires.is_some_and(|exp| exp <= now) => {
                db.map.remove(&mk);
                remove_from_index.push(mk);
            }
            Some(e) => {
                if e.expires.is_none_or(|exp| exp > deadline) {
                    e.expires = Some(deadline);
                }
            }
        }
    }
    if !remove_from_index.is_empty() {
        if let Some(e) = db.map.get_mut(root_keys) {
            if let Data::Set(s) = &mut e.data {
                for mk in remove_from_index {
                    s.remove(&mk);
                }
            }
        }
    }
    let has_members = db.set(root_keys)?.is_some_and(|s| !s.is_empty());
    if !has_members {
        db.sadd(root_keys, b"__closed")?;
    }
    if let Some(e) = db.map.get_mut(root_keys) {
        e.expires = Some(deadline);
    }
    db.sadd(seat_runs, root_hex)?;
    let mut has_open = false;
    if let Some(so) = seat_open {
        if let Some(e) = db.map.get_mut(so) {
            if let Data::Set(s) = &mut e.data {
                s.remove(root_hex);
            }
        }
        if db.set(so)?.is_some_and(|s| !s.is_empty()) {
            has_open = true;
        } else {
            db.map.remove(so);
        }
    }
    prune_seat_runs_mock(db, seat_runs, prefix);
    if has_open {
        if let Some(e) = db.map.get_mut(seat_runs) {
            e.expires = None;
        }
    } else if db.set(seat_runs)?.is_some_and(|s| !s.is_empty()) {
        if let Some(e) = db.map.get_mut(seat_runs) {
            e.expires = Some(deadline);
        }
    } else {
        db.map.remove(seat_runs);
    }
    Ok(())
}
