//! The brain flow-store relay route (`GET /v1/lite/flow-store/{key}`): Elsa
//! cells read the brain flow store through it, signed with a relay key (see
//! [`tamma_brain_core::flow_relay`]). Read only: one object per request, from
//! a served channel, never a listing.

use tamma_brain_core::flow_relay::{
    object_key, KeyRefusal, RelayKeys, FLOW_RELAY_KID_HEADER, FLOW_RELAY_SIG_HEADER,
    FLOW_RELAY_TS_HEADER, MAX_OBJECT_BYTES,
};

use crate::{
    packs::{StoreReader, TOO_LARGE},
    LiteResponse,
};

/// Retry hint when the relay cannot answer.
const RETRY_AFTER_SECS: &str = "30";

/// What the Worker hands the relay of one request.
pub struct RelayRequest<'a> {
    pub method: &'a str,
    /// The path as sent, without the query.
    pub path: &'a str,
    /// Whether the URL had a query string (refused).
    pub has_query: bool,
    /// Lower-case header names.
    pub headers: &'a [(String, String)],
}

impl RelayRequest<'_> {
    fn header(&self, name: &str) -> &str {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map_or("", |(_, v)| v.as_str())
    }
}

fn error(status: u16, code: &str) -> LiteResponse {
    let mut r = LiteResponse::json_bytes(status, format!(r#"{{"code":"{code}"}}"#).into_bytes());
    r.headers.push(("cache-control".into(), "no-store".into()));
    r
}

fn unavailable() -> LiteResponse {
    let mut r = error(503, "UNAVAILABLE");
    r.headers
        .push(("retry-after".into(), RETRY_AFTER_SECS.into()));
    r
}

/// Answer one relay request. `keys` is `None` when the Worker has no relay
/// keys: then nothing is served. Nothing about the request's headers or key
/// material is logged.
pub async fn relay_flow_store<R: StoreReader>(
    reader: &R,
    keys: Option<&RelayKeys>,
    channels: &[String],
    req: &RelayRequest<'_>,
    now_ms: u64,
    log: &dyn Fn(&str),
) -> LiteResponse {
    if req.method != "GET" {
        let mut r = error(405, "METHOD_NOT_ALLOWED");
        r.headers.push(("allow".into(), "GET".into()));
        return r;
    }
    let Some(keys) = keys else {
        log("flow store relay: no relay keys set");
        return unavailable();
    };
    if !keys.verify(
        req.path,
        req.header(FLOW_RELAY_KID_HEADER),
        req.header(FLOW_RELAY_TS_HEADER),
        req.header(FLOW_RELAY_SIG_HEADER),
        now_ms,
    ) {
        return error(401, "UNAUTHORIZED");
    }
    if req.has_query {
        return error(400, "BAD_REQUEST");
    }
    let key = match object_key(req.path, channels) {
        Ok(k) => k,
        Err(KeyRefusal::Malformed) => return error(400, "BAD_REQUEST"),
        Err(KeyRefusal::OtherChannel) => return error(404, "NOT_FOUND"),
    };
    match reader.get(key, MAX_OBJECT_BYTES).await {
        Ok(Some(body)) => LiteResponse {
            status: 200,
            headers: vec![
                ("content-type".into(), "application/octet-stream".into()),
                ("cache-control".into(), "no-store".into()),
            ],
            body,
        },
        Ok(None) => error(404, "NOT_FOUND"),
        Err(e) if e.contains(TOO_LARGE) => {
            log(&format!("flow store relay: {e}"));
            error(502, "TOO_LARGE")
        }
        Err(e) => {
            log(&format!("flow store relay: {e}"));
            unavailable()
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, collections::BTreeMap};

    use tamma_brain_core::flow_relay::{RelayKey, FLOW_RELAY_PREFIX};

    use super::*;
    use crate::packs::now_or_never;

    const NOW: u64 = 1_800_000_000_000;
    // Made-up test keys: bytes 0..31 and 32..63.
    const KEY_A: &str = "r-a:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";
    const KEY_B: &str = "r-b:ICEiIyQlJicoKSorLC0uLzAxMjM0NTY3ODk6Ozw9Pj8";

    fn key(kid: &str, first: u8) -> RelayKey {
        let mut m = [0u8; 32];
        for (i, b) in m.iter_mut().enumerate() {
            *b = first + i as u8;
        }
        RelayKey::new(kid, m).expect("key")
    }

    fn store() -> BTreeMap<String, Vec<u8>> {
        BTreeMap::from([
            ("production/index.json".into(), b"{\"seq\":1}".to_vec()),
            ("production/sample/1.0.0.json".into(), b"{}".to_vec()),
            ("staging/index.json".into(), b"{\"seq\":9}".to_vec()),
            (
                "production/big.json".into(),
                vec![b'x'; MAX_OBJECT_BYTES + 1],
            ),
        ])
    }

    struct Broken;
    impl StoreReader for Broken {
        async fn get(&self, _: &str, _: usize) -> Result<Option<Vec<u8>>, String> {
            Err("bucket unavailable".into())
        }
    }

    fn signed(k: &RelayKey, path: &str, ts: u64) -> Vec<(String, String)> {
        vec![
            (FLOW_RELAY_KID_HEADER.into(), k.kid.clone()),
            (FLOW_RELAY_TS_HEADER.into(), ts.to_string()),
            (FLOW_RELAY_SIG_HEADER.into(), k.sign(path, ts)),
        ]
    }

    struct Call {
        status: u16,
        body: Vec<u8>,
        headers: Vec<(String, String)>,
        logs: Vec<String>,
    }

    fn call<R: StoreReader>(
        reader: &R,
        keys: Option<&str>,
        method: &str,
        path: &str,
        has_query: bool,
        headers: &[(String, String)],
    ) -> Call {
        let keys = keys.map(|k| RelayKeys::parse(k).expect("keys"));
        let channels = vec!["production".to_string()];
        let logs = RefCell::new(Vec::new());
        let log = |m: &str| logs.borrow_mut().push(m.to_string());
        let req = RelayRequest {
            method,
            path,
            has_query,
            headers,
        };
        let r = now_or_never(relay_flow_store(
            reader,
            keys.as_ref(),
            &channels,
            &req,
            NOW,
            &log,
        ))
        .expect("the store never waits");
        Call {
            status: r.status,
            body: r.body,
            headers: r.headers,
            logs: logs.into_inner(),
        }
    }

    fn path(key: &str) -> String {
        format!("{FLOW_RELAY_PREFIX}{key}")
    }

    fn code(c: &Call) -> String {
        String::from_utf8(c.body.clone()).expect("utf-8")
    }

    fn header<'a>(c: &'a Call, name: &str) -> Option<&'a str> {
        c.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    #[test]
    fn a_signed_read_returns_the_object_unchanged() {
        let p = path("production/index.json");
        let c = call(
            &store(),
            Some(KEY_A),
            "GET",
            &p,
            false,
            &signed(&key("r-a", 0), &p, NOW),
        );
        assert_eq!(c.status, 200);
        assert_eq!(c.body, b"{\"seq\":1}");
        assert_eq!(header(&c, "cache-control"), Some("no-store"));
        assert_eq!(header(&c, "content-type"), Some("application/octet-stream"));
    }

    #[test]
    fn both_keys_are_accepted_during_a_rollover() {
        let p = path("production/sample/1.0.0.json");
        let both = format!("{KEY_A},{KEY_B}");
        for k in [key("r-a", 0), key("r-b", 32)] {
            let c = call(
                &store(),
                Some(&both),
                "GET",
                &p,
                false,
                &signed(&k, &p, NOW),
            );
            assert_eq!(c.status, 200, "{}", k.kid);
        }
        // Once the old key is dropped, it is refused.
        let c = call(
            &store(),
            Some(KEY_B),
            "GET",
            &p,
            false,
            &signed(&key("r-a", 0), &p, NOW),
        );
        assert_eq!(c.status, 401);
    }

    #[test]
    fn bad_or_missing_signatures_are_refused() {
        let p = path("production/index.json");
        let a = key("r-a", 0);
        let other = path("production/sample/1.0.0.json");
        let cases: Vec<(&str, Vec<(String, String)>)> = vec![
            ("none", vec![]),
            ("other path", signed(&a, &other, NOW)),
            ("stale", signed(&a, &p, NOW - MAX_SKEW_MS_PLUS)),
            ("future", signed(&a, &p, NOW + MAX_SKEW_MS_PLUS)),
            ("unknown kid", signed(&key("r-z", 0), &p, NOW)),
            (
                "wrong key",
                signed(&RelayKey::new("r-a", [7; 32]).expect("key"), &p, NOW),
            ),
        ];
        for (name, h) in cases {
            let c = call(&store(), Some(KEY_A), "GET", &p, false, &h);
            assert_eq!(c.status, 401, "{name}");
            assert_eq!(code(&c), r#"{"code":"UNAUTHORIZED"}"#, "{name}");
        }
    }

    const MAX_SKEW_MS_PLUS: u64 = tamma_brain_core::flow_relay::MAX_SKEW_MS + 1;

    #[test]
    fn only_get_is_served() {
        let p = path("production/index.json");
        for m in ["PUT", "DELETE", "POST", "HEAD"] {
            let c = call(
                &store(),
                Some(KEY_A),
                m,
                &p,
                false,
                &signed(&key("r-a", 0), &p, NOW),
            );
            assert_eq!(c.status, 405, "{m}");
            assert_eq!(header(&c, "allow"), Some("GET"));
        }
    }

    #[test]
    fn without_keys_nothing_is_served() {
        let p = path("production/index.json");
        let c = call(
            &store(),
            None,
            "GET",
            &p,
            false,
            &signed(&key("r-a", 0), &p, NOW),
        );
        assert_eq!(c.status, 503);
        assert_eq!(header(&c, "retry-after"), Some("30"));
        assert!(c.body.windows(4).all(|w| w != b"seq\""));
    }

    #[test]
    fn listings_queries_and_other_channels_are_refused() {
        let a = key("r-a", 0);
        for (key_path, status) in [
            ("production/", 400),
            ("production", 400),
            ("production/../staging/index.json", 400),
            ("production//index.json", 400),
            ("production/a b.json", 400),
            ("staging/index.json", 404),
            ("production/missing.json", 404),
        ] {
            let p = path(key_path);
            let c = call(
                &store(),
                Some(KEY_A),
                "GET",
                &p,
                false,
                &signed(&a, &p, NOW),
            );
            assert_eq!(c.status, status, "{key_path}");
            assert!(!code(&c).contains("seq"), "{key_path}");
        }
        let p = path("production/index.json");
        let c = call(&store(), Some(KEY_A), "GET", &p, true, &signed(&a, &p, NOW));
        assert_eq!(c.status, 400);
    }

    #[test]
    fn store_errors_are_logged_without_request_details() {
        let a = key("r-a", 0);
        let p = path("production/big.json");
        let h = signed(&a, &p, NOW);
        let c = call(&store(), Some(KEY_A), "GET", &p, false, &h);
        assert_eq!(c.status, 502);
        assert_eq!(code(&c), r#"{"code":"TOO_LARGE"}"#);

        let p = path("production/index.json");
        let h = signed(&a, &p, NOW);
        let c = call(&Broken, Some(KEY_A), "GET", &p, false, &h);
        assert_eq!(c.status, 503);
        assert_eq!(header(&c, "retry-after"), Some("30"));
        assert_eq!(c.logs, ["flow store relay: bucket unavailable"]);
        let sig = &h[2].1;
        for l in &c.logs {
            assert!(!l.contains(sig.as_str()) && !l.contains("AAECAw"));
        }
    }
}
