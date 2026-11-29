//! A small, bounded, synchronous Redis connection pool.
//!
//! The brain's store traits are synchronous (they sit on the hot path and are
//! called from inside axum handlers), so this pool hands out blocking
//! [`redis::Connection`]s. Every socket operation is bounded by the configured
//! timeout, and when called from a multi-threaded Tokio runtime the work is
//! wrapped in [`tokio::task::block_in_place`] so the executor can move other
//! tasks off the blocked worker. On a current-thread runtime (unit tests) the
//! call simply blocks — `block_in_place` would panic there.

use std::{
    sync::{Condvar, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use redis::{Client, Connection, ConnectionLike, RedisError, RedisResult};

/// Pool configuration.
#[derive(Clone)]
pub struct RedisConfig {
    /// `redis://` or `rediss://` URL. May carry credentials, so it is never
    /// logged and [`RedisConfig`]'s `Debug` output redacts it.
    url: String,
    /// Key namespace, default [`crate::DEFAULT_PREFIX`].
    pub prefix: String,
    /// Maximum open connections (idle + in use).
    pub pool_size: usize,
    /// Connect / read / write timeout, and the maximum wait for a free
    /// connection when the pool is exhausted.
    pub timeout: Duration,
}

impl std::fmt::Debug for RedisConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RedisConfig")
            .field("url", &"<redacted>")
            .field("prefix", &self.prefix)
            .field("pool_size", &self.pool_size)
            .field("timeout", &self.timeout)
            .finish()
    }
}

impl RedisConfig {
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            prefix: crate::DEFAULT_PREFIX.to_string(),
            pool_size: 16,
            timeout: Duration::from_millis(500),
        }
    }

    pub fn with_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.prefix = prefix.into();
        self
    }

    pub fn with_pool_size(mut self, n: usize) -> Self {
        self.pool_size = n;
        self
    }

    pub fn with_timeout(mut self, t: Duration) -> Self {
        self.timeout = t;
        self
    }

    /// Whether the URL requests TLS (`rediss://`).
    pub fn is_tls(&self) -> bool {
        self.url.starts_with("rediss://")
    }
}

/// Pool construction / validation error. Never contains the URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError(pub &'static str);

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for ConfigError {}

struct PoolState {
    idle: Vec<Connection>,
    /// Connections currently checked out or being opened.
    busy: usize,
}

/// Bounded pool of blocking connections.
pub struct RedisPool {
    client: Client,
    state: Mutex<PoolState>,
    freed: Condvar,
    max: usize,
    timeout: Duration,
}

impl std::fmt::Debug for RedisPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RedisPool")
            .field("max", &self.max)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

/// Run `f` so that it may block: `block_in_place` on a multi-threaded Tokio
/// runtime, a plain call otherwise.
pub(crate) fn blocking<T>(f: impl FnOnce() -> T) -> T {
    match tokio::runtime::Handle::try_current() {
        Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(f)
        }
        _ => f(),
    }
}

fn lock(m: &Mutex<PoolState>) -> MutexGuard<'_, PoolState> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// Errors after which the connection must not be reused (and a single retry
/// on a fresh connection is reasonable).
fn is_transport_error(e: &RedisError) -> bool {
    e.is_io_error() || e.is_connection_dropped() || e.is_timeout() || e.is_connection_refusal()
}

impl RedisPool {
    pub fn new(cfg: &RedisConfig) -> Result<Self, ConfigError> {
        if !(cfg.url.starts_with("redis://") || cfg.url.starts_with("rediss://")) {
            return Err(ConfigError(
                "TAMMA_BRAIN_REDIS_URL must start with redis:// or rediss://",
            ));
        }
        if cfg.pool_size == 0 || cfg.pool_size > 1024 {
            return Err(ConfigError("redis pool size must be between 1 and 1024"));
        }
        if cfg.timeout.is_zero() {
            return Err(ConfigError("redis timeout must be positive"));
        }
        let client =
            Client::open(cfg.url.as_str()).map_err(|_| ConfigError("invalid redis URL"))?;
        Ok(Self {
            client,
            state: Mutex::new(PoolState {
                idle: Vec::new(),
                busy: 0,
            }),
            freed: Condvar::new(),
            max: cfg.pool_size,
            timeout: cfg.timeout,
        })
    }

    fn open(&self) -> RedisResult<Connection> {
        let con = self.client.get_connection_with_timeout(self.timeout)?;
        con.set_read_timeout(Some(self.timeout))?;
        con.set_write_timeout(Some(self.timeout))?;
        Ok(con)
    }

    /// Check out a connection: an idle one, a newly opened one if below the
    /// cap, or wait (bounded by the timeout) for one to be returned.
    fn checkout(&self) -> RedisResult<Connection> {
        let deadline = Instant::now() + self.timeout;
        let mut st = lock(&self.state);
        loop {
            if let Some(c) = st.idle.pop() {
                st.busy += 1;
                return Ok(c);
            }
            if st.busy < self.max {
                st.busy += 1;
                drop(st);
                return self.open().inspect_err(|_| self.release(None));
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(RedisError::from(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "redis pool exhausted",
                )));
            }
            st = self
                .freed
                .wait_timeout(st, deadline - now)
                .map(|(g, _)| g)
                .unwrap_or_else(|p| p.into_inner().0);
        }
    }

    /// Return a connection (`Some`) or account for a discarded one (`None`).
    fn release(&self, con: Option<Connection>) {
        let mut st = lock(&self.state);
        st.busy = st.busy.saturating_sub(1);
        if let Some(c) = con {
            if c.is_open() {
                st.idle.push(c);
            }
        }
        drop(st);
        self.freed.notify_one();
    }

    fn try_once<T>(&self, f: &mut impl FnMut(&mut Connection) -> RedisResult<T>) -> RedisResult<T> {
        let mut con = self.checkout()?;
        let out = f(&mut con);
        match &out {
            Err(e) if is_transport_error(e) => self.release(None),
            _ => self.release(Some(con)),
        }
        out
    }

    /// Run `f` on a pooled connection. A transport failure discards the
    /// connection and retries once on a fresh one (pooled sockets may have
    /// been closed by the server while idle). Every store operation is
    /// written so that a retry after an ambiguous failure is safe.
    pub fn with_conn<T>(
        &self,
        mut f: impl FnMut(&mut Connection) -> RedisResult<T>,
    ) -> RedisResult<T> {
        blocking(|| match self.try_once(&mut f) {
            Err(e) if is_transport_error(&e) => self.try_once(&mut f),
            other => other,
        })
    }

    /// `PING`; `true` iff the server answered `PONG`.
    pub fn ping(&self) -> bool {
        self.with_conn(|c| redis::cmd("PING").query::<String>(c))
            .is_ok_and(|s| s == "PONG")
    }

    /// Number of idle pooled connections (diagnostics / tests).
    pub fn idle_connections(&self) -> usize {
        lock(&self.state).idle.len()
    }
}
