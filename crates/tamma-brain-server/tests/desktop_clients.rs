//! Tamma Desktop clients on the real cells, through this gateway: what a client
//! that declares only the capabilities it has always had gets, call by call.
//!
//! `real_cell_desktop_clients` (run.sh, on the compose cells, after
//! real_cell_contract) drives the store's flows as five clients do, each on a
//! seat of its own:
//!
//! - `a`: Tamma Desktop 0.1.69 exactly (tamma-brain-client `capabilities_for`,
//!   `HEADER_CLIENT_CAPABILITIES`, devruns.rs and requirements.rs at that tag);
//! - `b`: tamma-desktop main (f1ff047), exactly what it sends: seven
//!   capabilities since its #1083 added `stage_prompts`;
//! - `c`: every capability before engine 17 (the nine the gateway took from
//!   the header before #119, and `file_issue`), and none of the four of
//!   engines 17 to 19.
//! - `d`: tamma-desktop #1099 (d305c7eb, unchanged at 5870dbb), "every start
//!   is v2": every start is in a run context, with the seven in its body and
//!   header (the dev runs and requirements with their own lists, as on main);
//! - `e`: `d` with the seven on the dev runs and requirements too (the fix
//!   #1099 is to get).
//!
//! `d` and `e` are never refused a listed flow, and drive each to its end.
//!
//! A start is sent as Desktop sends it (tamma-brain-client `service.rs`
//! `run_with_executor`, `client.rs` `post_with_caps`), in one of two shapes:
//!
//! - an ordinary start (`run_start`, `run_from_chat`: no run context): a body
//!   with no `protocol_version`, no `capabilities` and no `run_context`, and
//!   the headers `x-tamma-protocol-version: v2` and Desktop's
//!   `HEADER_CLIENT_CAPABILITIES`;
//! - a start in a run context (the hand-off from `desktop-requirements` to
//!   `desktop-issue-cycle`, the dev runs, `desktop-requirements`): protocol v2,
//!   a `run_context` and the capabilities list in the body
//!   (`capabilities_for(v2)`, or the dev runs' and requirements' own lists),
//!   and that list, joined with ",", in the header.
//!
//! The catalog sends Desktop's own header. next-step, respond (an answer, and
//! a resume of an interrupted client) and cancel send no capability header at
//! all, as Desktop does. A Desktop-only flow of the store (its file names the
//! desktop pool alone) needs a run context on the cell (Tamma #817,
//! `DesktopThreadProblem`): an ordinary start of it is refused with exactly
//! `400 {"code":"bad_request","message":"bad request: invalid_run_context"}`,
//! and a start of it in a run context (protocol v2) is then run to its end.
//!
//! Each flow the catalog lists is driven to its end where the test knows its
//! receipts (and its end is asserted); a listed flow it does not know how to
//! drive is started and cancelled (only `ship-release`). The coded
//! Desktop-only roots `desktop-coding`, `desktop-debug` and
//! `desktop-requirements` have made-up files in the store (generate.py), so
//! the cells have a version of each: each is started in a run context with the
//! variant's own list and driven to its end with the receipts the flow
//! runner's dry run of that file reports (requirements' approval answered
//! `approve` by the user). A refusal of any of the three fails the test,
//! rather than standing as an answer. Each flow the catalog leaves out is
//! started once, and its refusal kept.
//!
//! Every answer of `a`, `b`, `d` and `e` goes to a transcript
//! (`CELL_CONTRACT_TRANSCRIPT`), with ids, times, tokens and the brief's
//! per-seat watermark replaced by placeholders, and each compiled brief and
//! acceptance check (a coded flow's text names real pack prompts) kept as its
//! sha256 only: fixed answers. run.sh runs the
//! test twice, on tenants of its own (`CELL_CONTRACT_TENANT`); the two
//! transcripts must be the same (nothing the normalising keeps may vary), and
//! the same as the answers checked in for the cell build
//! (tests/cell-contract/desktop-clients/<cell commit>.txt). `c` runs with no
//! fixed answers: its flows are driven and its answers asserted as above.
//!
//! Call types no store flow emits are left to the mock-cell tests.

mod common;

use std::{collections::BTreeMap, fmt::Write as _, sync::Arc, time::Duration};

use axum::http::StatusCode;
use common::*;
use serde_json::{json, Value};
use tamma_brain_core::{
    cells::{CellDirectory, CellServiceKey},
    watermark,
};
use tamma_brain_protocol::{admin::AdminRegisterCellRequest, CellPool};
use tamma_brain_server::backend::{build_cell_http_client, ElsaCellSettings};

const CAPS_HEADER: &str = "x-tamma-client-capabilities";
const VERSION_HEADER: &str = "x-tamma-protocol-version";

/// One client: the list a start in a run context declares
/// (`capabilities_for(v2)`), the header of its catalog fetch and ordinary
/// starts (`HEADER_CLIENT_CAPABILITIES`), and the lists of the starts with
/// lists of their own.
struct Variant {
    name: &'static str,
    context_caps: &'static [&'static str],
    header: &'static str,
    /// (workflow, capabilities): starts whose body has a list of its own.
    own_lists: &'static [(&'static str, &'static [&'static str])],
    /// Every start is in a run context (no ordinary start at all).
    every_start_in_context: bool,
    /// Its answers go to the transcript, which run.sh compares with the
    /// answers checked in for the cell build.
    fixed_answers: bool,
    /// What the catalog lists for it (available entries, in the catalog's
    /// order), on every cell build: the store's Desktop roots its
    /// capabilities reach, and the coded ones.
    catalog: &'static [&'static str],
}

/// The catalog of a client with Desktop 0.1.69's header.
const LISTED_A: &[&str] = &[
    "desktop-coding",
    "desktop-debug",
    "desktop-issue-cycle",
    "desktop-requirements",
    "fix-and-check",
    "hold-notes",
    "local-notes",
    "sort-out",
];
/// With `calls_and_fill`, `seats` and `stage_prompts` too: plan, spec and
/// spike.
const LISTED_B: &[&str] = &[
    "desktop-coding",
    "desktop-debug",
    "desktop-issue-cycle",
    "desktop-requirements",
    "fix-and-check",
    "hold-notes",
    "local-notes",
    "plan",
    "sort-out",
    "spec",
    "spike",
];
/// With every capability before engine 17: every Desktop root of the store
/// but the four of engines 17 to 19 (and `research`, switched off).
const LISTED_C: &[&str] = &[
    "desktop-coding",
    "desktop-debug",
    "desktop-issue-cycle",
    "desktop-requirements",
    "file-issues",
    "fix-and-check",
    "hold-notes",
    "local-notes",
    "plan",
    "publish-release",
    "ship-release",
    "sort-out",
    "spec",
    "spike",
    "split-work",
];

/// The flows a Desktop client starts in a run context only.
const CONTEXT_FLOWS: [&str; 3] = ["desktop-coding", "desktop-debug", "desktop-requirements"];

/// The store's Desktop-only flows (their files name the desktop pool alone).
const DESKTOP_ONLY_FILES: [&str; 1] = ["local-notes"];

const VARIANTS: [Variant; 5] = [
    // Tamma Desktop 0.1.69: protocol.rs `capabilities_for(V2)` and
    // `HEADER_CLIENT_CAPABILITIES`; devruns.rs:77 and requirements.rs:38.
    Variant {
        name: "a (Desktop 0.1.69)",
        context_caps: &[
            "file_issue",
            "optional_max_turns",
            "reads_stages",
            "for_each",
        ],
        header: "optional_max_turns,reads_stages,for_each",
        own_lists: &[
            ("desktop-coding", &["file_issue", "optional_max_turns"]),
            ("desktop-debug", &["file_issue", "optional_max_turns"]),
            ("desktop-requirements", &["optional_max_turns"]),
        ],
        every_start_in_context: false,
        fixed_answers: true,
        catalog: LISTED_A,
    },
    // tamma-desktop main at f1ff047 (with #1083, Engine 13 stage prompts):
    // protocol.rs `capabilities_for(V2)` and `HEADER_CLIENT_CAPABILITIES`;
    // devruns.rs:77 and requirements.rs:38.
    Variant {
        name: "b (Desktop main)",
        context_caps: &[
            "file_issue",
            "optional_max_turns",
            "reads_stages",
            "for_each",
            "calls_and_fill",
            "seats",
            "stage_prompts",
        ],
        header: "optional_max_turns,reads_stages,for_each,calls_and_fill,seats,stage_prompts",
        own_lists: &[
            (
                "desktop-coding",
                &["file_issue", "optional_max_turns", "reads_stages"],
            ),
            (
                "desktop-debug",
                &["file_issue", "optional_max_turns", "reads_stages"],
            ),
            (
                "desktop-requirements",
                &["optional_max_turns", "reads_stages"],
            ),
        ],
        every_start_in_context: false,
        fixed_answers: true,
        catalog: LISTED_B,
    },
    // tamma-desktop #1099 at d305c7eb ("every start is v2"): every start,
    // plain ones too, is v2 with a run context and protocol.rs
    // `START_CAPABILITIES` (the seven) in its body and, joined, in its
    // header (client.rs `start_run_on`). The dev runs and requirements keep
    // their own lists, which #1099 does not change (devruns.rs:77,
    // requirements.rs:38 at d305c7eb). The catalog sends
    // `HEADER_CLIENT_CAPABILITIES`, as on main.
    Variant {
        name: "d (Desktop #1099)",
        context_caps: &[
            "file_issue",
            "optional_max_turns",
            "reads_stages",
            "for_each",
            "calls_and_fill",
            "seats",
            "stage_prompts",
        ],
        header: "optional_max_turns,reads_stages,for_each,calls_and_fill,seats,stage_prompts",
        own_lists: &[
            (
                "desktop-coding",
                &["file_issue", "optional_max_turns", "reads_stages"],
            ),
            (
                "desktop-debug",
                &["file_issue", "optional_max_turns", "reads_stages"],
            ),
            (
                "desktop-requirements",
                &["optional_max_turns", "reads_stages"],
            ),
        ],
        every_start_in_context: true,
        fixed_answers: true,
        catalog: LISTED_B,
    },
    // (d) with the fix #1099 still lacks (its head 5870dbb leaves devruns.rs
    // and requirements.rs as they were): the dev runs and requirements send
    // the seven too. No list of their own, so every start declares the seven.
    Variant {
        name: "e (Desktop #1099, the seven on every start)",
        context_caps: &[
            "file_issue",
            "optional_max_turns",
            "reads_stages",
            "for_each",
            "calls_and_fill",
            "seats",
            "stage_prompts",
        ],
        header: "optional_max_turns,reads_stages,for_each,calls_and_fill,seats,stage_prompts",
        own_lists: &[],
        every_start_in_context: true,
        fixed_answers: true,
        catalog: LISTED_B,
    },
    // Every capability before engine 17.
    Variant {
        name: "c (every capability before engine 17)",
        context_caps: &[
            "file_issue",
            "optional_max_turns",
            "reads_stages",
            "for_each",
            "calls_and_fill",
            "seats",
            "for_each_flows",
            "stage_prompts",
            "data_calls",
            "release_publish",
        ],
        header: "optional_max_turns,reads_stages,for_each,calls_and_fill,seats,\
                         for_each_flows,stage_prompts,data_calls,release_publish",
        own_lists: &[
            ("desktop-coding", &["file_issue", "optional_max_turns"]),
            ("desktop-debug", &["file_issue", "optional_max_turns"]),
            ("desktop-requirements", &["optional_max_turns"]),
        ],
        every_start_in_context: false,
        fixed_answers: false,
        catalog: LISTED_C,
    },
];

/// The Desktop pool's roots of the store (tests/cell-contract/flows) and the
/// coded flows a Desktop client starts, in the order the test takes them.
/// Each is driven, started and cancelled, or refused, as its catalog says.
const FLOWS: [&str; 22] = [
    "desktop-issue-cycle",
    "local-notes",
    "hold-notes",
    "fix-and-check",
    "sort-out",
    "plan",
    "spec",
    "split-work",
    "spike",
    "file-issues",
    "publish-release",
    "ship-release",
    "desktop-coding",
    "desktop-debug",
    "desktop-requirements",
    // Engines 17 to 19, 21 and 22: no variant declares their capabilities.
    "look-first",
    "merge-when-green",
    "drop-preview",
    "sample-repositories",
    "tidy-branches",
    "answer-reviews",
    "review-changes",
];

/// The flows of engines 17 to 19, 21 and 22 (CELL_CONTRACT_CELL_ENGINE says
/// which the cells have).
const NEWER: [(&str, u32); 7] = [
    ("look-first", 17),
    ("merge-when-green", 18),
    ("drop-preview", 18),
    ("sample-repositories", 19),
    ("tidy-branches", 21),
    ("answer-reviews", 21),
    ("review-changes", 22),
];

/// The coded flows: the cell's own rules, each with a made-up file in the
/// store (generate.py); every variant's catalog lists them.
const CODED: [&str; 4] = [
    "desktop-issue-cycle",
    "desktop-coding",
    "desktop-debug",
    "desktop-requirements",
];

fn contract_gateway() -> Harness {
    use std::env::var;
    use tamma_brain_core::util::b64d;
    let directory = Arc::new(CellDirectory::default());
    let http = build_cell_http_client(Duration::from_secs(2), Duration::from_secs(15), true)
        .expect("cell HTTP/2 client");
    let mut settings = ElsaCellSettings::new(http);
    for (pool, url_env, key_env) in [
        (CellPool::Desktop, "DESKTOP_CELL_URL", "CELL_KEY_DESKTOP"),
        (CellPool::Saas, "SAAS_CELL_URL", "CELL_KEY_SAAS"),
    ] {
        directory
            .register_cell(&AdminRegisterCellRequest {
                pool,
                cell_id: format!("{}-cell-1", pool.as_str()),
                base_url: var(url_env).expect("cell URL"),
                region: "local".into(),
                weight: 100,
                max_tenants: 0,
            })
            .expect("register cell");
        let key = CellServiceKey::new(
            &b64d(&var(key_env).expect("pool key environment")).expect("base64url pool key"),
        )
        .expect("valid pool key");
        match pool {
            CellPool::Desktop => settings.desktop_key = Some(key),
            CellPool::Saas => settings.saas_key = Some(key),
        }
    }
    Harness::with(Options {
        live_clock: true,
        cell_settings: Some(settings),
        cells: directory,
        ..Options::default()
    })
}

/// The answers so far, normalised, one line each.
struct Transcript {
    out: String,
    tenant: String,
}

impl Transcript {
    fn keep(&mut self, label: &str, r: &Resp) {
        let body = normalised(&r.body, &self.tenant);
        writeln!(
            self.out,
            "{label} | {} | {}",
            r.status.as_u16(),
            canonical(&body)
        )
        .expect("write");
    }
}

/// `v` with every map's keys in order, on one line.
fn canonical(v: &Value) -> String {
    fn sorted(v: &Value) -> Value {
        match v {
            Value::Object(m) => {
                let s: BTreeMap<&String, Value> = m.iter().map(|(k, v)| (k, sorted(v))).collect();
                Value::Object(s.into_iter().map(|(k, v)| (k.clone(), v)).collect())
            }
            Value::Array(a) => Value::Array(a.iter().map(sorted).collect()),
            other => other.clone(),
        }
    }
    let mut s = String::new();
    write_sorted(&sorted(v), &mut s);
    s
}

/// serde_json keeps a map's order only with `preserve_order`; write the keys in
/// order whatever the features.
fn write_sorted(v: &Value, out: &mut String) {
    match v {
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            out.push('{');
            for (n, k) in keys.iter().enumerate() {
                if n > 0 {
                    out.push(',');
                }
                out.push_str(&Value::String((*k).clone()).to_string());
                out.push(':');
                write_sorted(&m[*k], out);
            }
            out.push('}');
        }
        Value::Array(a) => {
            out.push('[');
            for (n, x) in a.iter().enumerate() {
                if n > 0 {
                    out.push(',');
                }
                write_sorted(x, out);
            }
            out.push(']');
        }
        other => out.push_str(&other.to_string()),
    }
}

/// `body` as the transcript keeps it. Each rule replaces exactly the value
/// that differs from run to run, and nothing next to it:
///
/// - the value of a key ending in `token`: `<token>` (whether it was there
///   is kept, never what it was);
/// - a clock time in milliseconds (a key `at_ms`, `elapsed_ms` or
///   `duration_ms`, or one ending in `_` and one of them, when not 0: 0 is
///   "no deadline"): `<ms>`;
/// - `watermark_id`, `directive_hash` and `etag` (per seat): `<key>`;
/// - `receipt_chain_hash` (a hash of the run's ids and receipts), checked to
///   be 64 lowercase hex digits: `<receipt_chain_hash>`;
/// - in every string: the tenant, `<tenant>`; an ISO-8601 time, `<time>`;
///   a UUID, `<id>`;
/// - in the value of an id key (`id`, `*_id`, `*_ids`), also each `-`/`_`
///   separated part that is a random id (scrub_word): `w_<id>`;
/// - in every string (a `compiled_brief`, a stage prompt's part), the
///   watermark block (without_watermark); a `compiled_brief` has exactly one.
fn normalised(body: &Value, tenant: &str) -> Value {
    normalised_in(body, tenant, false)
}

fn id_key(k: &str) -> bool {
    k == "id" || k.ends_with("_id") || k.ends_with("_ids")
}

fn normalised_in(body: &Value, tenant: &str, ids: bool) -> Value {
    match body {
        Value::Object(m) => Value::Object(
            m.iter()
                .map(|(k, v)| {
                    let lk = k.to_ascii_lowercase();
                    let v = if lk.ends_with("token") {
                        if v.is_null() {
                            Value::Null
                        } else {
                            json!("<token>")
                        }
                    } else if ["at_ms", "elapsed_ms", "duration_ms"]
                        .iter()
                        .any(|c| lk == *c || lk.ends_with(&format!("_{c}")))
                        && v.as_u64().is_some_and(|x| x > 0)
                    {
                        json!("<ms>")
                    } else if lk == "watermark_id" || lk == "directive_hash" || lk == "etag" {
                        if v.is_null() {
                            Value::Null
                        } else {
                            json!(format!("<{lk}>"))
                        }
                    } else if lk == "receipt_chain_hash" && !v.is_null() {
                        assert!(
                            v.as_str().is_some_and(|h| h.len() == 64
                                && h.bytes()
                                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))),
                            "receipt_chain_hash is not 64 lowercase hex digits: {v}"
                        );
                        json!("<receipt_chain_hash>")
                    } else if HASHED_TEXT.contains(&lk.as_str()) {
                        if lk == "compiled_brief" {
                            if let Some(brief) = v.as_str() {
                                assert_eq!(
                                    without_watermark(brief).1,
                                    1,
                                    "a compiled brief without exactly one watermark block"
                                );
                            }
                        }
                        strings_hashed(&normalised_in(v, tenant, false))
                    } else {
                        normalised_in(v, tenant, id_key(&lk))
                    };
                    (k.clone(), v)
                })
                .collect(),
        ),
        Value::Array(a) => Value::Array(a.iter().map(|x| normalised_in(x, tenant, ids)).collect()),
        Value::String(s) => json!(scrub(&without_watermark(s).0, tenant, ids)),
        other => other.clone(),
    }
}

/// The fields that carry a stage's text as the cell compiles it: for a coded
/// flow, the cell's own built-in text, which names real pack prompts. The
/// transcript keeps each string's hash (after the normalising above, so the
/// per-seat watermark and the tenant do not enter it), never the text: any
/// change still shows. The store's made-up prompt texts (`prompt.parts[].text`)
/// stay as they are.
const HASHED_TEXT: [&str; 2] = ["compiled_brief", "acceptance_checks"];

/// The text with each watermark block replaced by the line
/// `<working agreements>`. A block is exactly what tamma-brain-core
/// `watermark::render` writes for some tag: the line `## Working
/// agreements`, a blank line, and its eight bullet lines (checked with
/// `watermark::extract` and `render`). Any other line titled "Working
/// agreements" (another heading, a block with lines missing, changed or
/// added) fails the test. Also returns how many blocks it replaced.
fn without_watermark(text: &str) -> (String, usize) {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let mut out = String::with_capacity(text.len());
    let (mut i, mut blocks) = (0, 0);
    while i < lines.len() {
        let title = lines[i]
            .trim()
            .trim_start_matches('#')
            .trim()
            .trim_end_matches(':');
        if !title.eq_ignore_ascii_case("working agreements") {
            out.push_str(lines[i]);
            i += 1;
            continue;
        }
        let end = (i + 10).min(lines.len());
        let block: String = lines[i..end].concat();
        let tag = watermark::extract(&block).unwrap_or_else(|| {
            panic!("a Working agreements line that starts no watermark block: {block:?}")
        });
        assert_eq!(
            block,
            watermark::render(tag),
            "not the watermark block as render writes it"
        );
        let next = lines.get(end).map(|l| l.trim_start());
        assert!(
            !next.is_some_and(|l| l.starts_with("- ") || l.starts_with("* ")),
            "a bullet after the watermark block's eight: {next:?}"
        );
        out.push_str("<working agreements>\n");
        blocks += 1;
        i = end;
    }
    (out, blocks)
}

/// `s` with the tenant, ISO times and UUIDs replaced, and with `ids` (the
/// value of an id key) also each part of a word that is a random id.
fn scrub(s: &str, tenant: &str, ids: bool) -> String {
    let s = if tenant.is_empty() {
        s.to_string()
    } else {
        s.replace(tenant, "<tenant>")
    };
    let mut out = String::with_capacity(s.len());
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        // ISO-8601 time: 2026-12-23T10:11:12(.123)(Z|+00:00)
        if let Some(n) = iso_time_len(&b[i..]) {
            out.push_str("<time>");
            i += n;
            continue;
        }
        let run = b[i..]
            .iter()
            .take_while(|c| c.is_ascii_alphanumeric() || **c == b'-' || **c == b'_')
            .count();
        if run > 0 {
            out.push_str(&scrub_word(&s[i..i + run], ids));
            i += run;
            continue;
        }
        let ch = s[i..].chars().next().expect("char");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_uuid(p: &str) -> bool {
    let parts: Vec<&str> = p.split('-').collect();
    parts.len() == 5
        && [8, 4, 4, 4, 12]
            .iter()
            .zip(&parts)
            .all(|(n, x)| x.len() == *n && x.chars().all(|c| c.is_ascii_hexdigit()))
}

/// A word (letters, digits, '-' and '_') with each UUID in it replaced and,
/// with `ids`, each '-'/'_'-separated part that is a random id: 16 or more
/// hex digits, 10 or more digits, or 20 or more characters with letters and
/// digits mixed. The separators and the other parts are kept.
fn scrub_word(word: &str, ids: bool) -> String {
    let b = word.as_bytes();
    if b.len() >= 36 {
        for start in 0..=b.len() - 36 {
            let at_edge = start == 0 || !b[start - 1].is_ascii_hexdigit();
            let end = start + 36;
            let ends = end == b.len() || !b[end].is_ascii_hexdigit();
            if at_edge && ends && is_uuid(&word[start..end]) {
                return format!(
                    "{}<id>{}",
                    scrub_word(&word[..start], ids),
                    scrub_word(&word[end..], ids)
                );
            }
        }
    }
    if !ids {
        return word.to_string();
    }
    let idlike = |p: &str| {
        (p.len() >= 16 && p.chars().all(|c| c.is_ascii_hexdigit()))
            || (p.len() >= 10 && p.chars().all(|c| c.is_ascii_digit()))
            || (p.len() >= 20
                && p.chars().any(|c| c.is_ascii_digit())
                && p.chars().any(|c| c.is_ascii_alphabetic()))
    };
    let mut out = String::new();
    let mut part = String::new();
    for c in word.chars() {
        if c == '-' || c == '_' {
            out.push_str(if idlike(&part) { "<id>" } else { &part });
            out.push(c);
            part.clear();
        } else {
            part.push(c);
        }
    }
    out.push_str(if idlike(&part) { "<id>" } else { &part });
    out
}

fn iso_time_len(b: &[u8]) -> Option<usize> {
    let d = |i: usize| b.get(i).is_some_and(|c| c.is_ascii_digit());
    let at = |i: usize, c: u8| b.get(i) == Some(&c);
    if !((0..4).all(d)
        && at(4, b'-')
        && d(5)
        && d(6)
        && at(7, b'-')
        && d(8)
        && d(9)
        && at(10, b'T')
        && d(11)
        && d(12)
        && at(13, b':')
        && d(14)
        && d(15))
    {
        return None;
    }
    let mut n = 16;
    if at(n, b':') && d(n + 1) && d(n + 2) {
        n += 3;
    }
    if at(n, b'.') {
        n += 1;
        while d(n) {
            n += 1;
        }
    }
    if at(n, b'Z') {
        n += 1;
    } else if (at(n, b'+') || at(n, b'-')) && d(n + 1) && d(n + 2) && at(n + 3, b':') {
        n += 6;
    }
    Some(n)
}

/// A client of one variant: its seat, and the transcript it adds to.
struct Desktop<'a> {
    c: Client<'a>,
    v: &'a Variant,
    t: Transcript,
}

impl Desktop<'_> {
    fn label(&self, what: &str) -> String {
        format!("{} | {what}", self.v.name)
    }

    fn keep(&mut self, what: &str, r: &Resp) {
        let l = self.label(what);
        self.t.keep(&l, r);
    }

    fn caps_for(&self, workflow: &str) -> &'static [&'static str] {
        self.v
            .own_lists
            .iter()
            .find(|(w, _)| *w == workflow)
            .map(|(_, caps)| *caps)
            .unwrap_or(self.v.context_caps)
    }

    /// `GET /v1/workflows/catalog` with Desktop's headers.
    async fn catalog(&mut self) -> Resp {
        let path = tamma_brain_protocol::WORKFLOW_CATALOG_PATH;
        let r = self
            .c
            .get_with(
                path,
                Some(self.c.proof("GET", path)),
                &[
                    ("accept", "application/json"),
                    (VERSION_HEADER, "v2"),
                    (CAPS_HEADER, self.v.header),
                ],
            )
            .await;
        self.keep("catalog", &r);
        r
    }

    /// A start as Desktop's `run_with_executor` sends it: ordinary (no run
    /// context), or in a run context (`context`), as the module says.
    async fn start(&mut self, label: &str, workflow: &str, issue: Value, context: bool) -> Resp {
        let mut issue = issue;
        // IssueContext never serialises `language`.
        if let Some(o) = issue.as_object_mut() {
            o.remove("language");
        }
        let r = if context {
            let caps = self.caps_for(workflow);
            let header = caps.join(",");
            self.c
                .post_with_headers(
                    "/v1/workflows/start",
                    json!({
                        "workflow_id": workflow,
                        "issue": issue,
                        "protocol_version": "v2",
                        "run_context": {"device_id": "desktop-clients-device",
                                        "thread_id": "desktop-clients-thread", "origin": "chat"},
                        "capabilities": caps,
                    }),
                    &[(VERSION_HEADER, "v2"), (CAPS_HEADER, &header)],
                )
                .await
        } else {
            self.c
                .post_with_headers(
                    "/v1/workflows/start",
                    json!({"workflow_id": workflow, "issue": issue}),
                    &[(VERSION_HEADER, "v2"), (CAPS_HEADER, self.v.header)],
                )
                .await
        };
        self.keep(&format!("start {label}"), &r);
        r
    }

    /// next-step with no capability header, as Desktop sends it (`Client::post`
    /// adds one on a start only; `Client::next` would repeat a start's sealed
    /// capabilities, which no variant declares).
    async fn step(&mut self, what: &str, cur: &mut Cursor, receipt: Value) -> (String, Resp) {
        let r = self
            .c
            .post(
                "/v1/workflows/next-step",
                json!({"run_token": cur.run_token, "step_seq": cur.step_seq,
                       "stage_id": cur.stage, "receipt": receipt}),
            )
            .await;
        self.keep(&format!("{what}: next-step at {}", cur.stage), &r);
        let kind = cur.apply(&r);
        (kind, r)
    }

    /// respond with no capability header.
    async fn respond(&mut self, what: &str, body: Value) -> Resp {
        let r = self.c.post("/v1/workflows/respond", body).await;
        self.keep(&format!("{what}: respond"), &r);
        r
    }

    async fn active(&mut self, what: &str) -> Resp {
        let r = self.c.post("/v1/workflows/active", json!({})).await;
        self.keep(&format!("{what}: active"), &r);
        r
    }

    async fn cancel(&mut self, what: &str, token: &Value) -> Resp {
        let r = self
            .c
            .post("/v1/workflows/cancel", json!({"run_token": token}))
            .await;
        self.keep(&format!("{what}: cancel"), &r);
        r
    }
}

fn as_role(mut receipt: Value, directive: &Value) -> Value {
    let role = &directive["role"];
    assert!(role.is_string(), "no role in {}", shown(directive));
    receipt["executed_role"] = role.clone();
    receipt
}

fn docs_task(labels: &[&str]) -> Value {
    let mut i = issue();
    let mut l: Vec<&str> = labels.to_vec();
    l.push("docs");
    i["labels"] = json!(l);
    i
}

fn child_cursor(child: &Value) -> Cursor {
    Cursor {
        run_token: child["child_run_token"].clone(),
        step_seq: child["directive"]["step_seq"]
            .as_u64()
            .expect("child sequence"),
        stage: child["directive"]["stage_id"]
            .as_str()
            .expect("child stage")
            .into(),
    }
}

fn ok(what: &str, r: &Resp) {
    assert_eq!(r.status, StatusCode::OK, "{what}: {}", shown(&r.body));
}

/// Steps on, each stage with a plain receipt in its role, until `stage`.
async fn ai_steps_to(
    d: &mut Desktop<'_>,
    what: &str,
    cur: &mut Cursor,
    mut step: Value,
    stage: &str,
) -> Value {
    while cur.stage != stage {
        let (kind, next) = d.step(what, cur, as_role(receipt(&[]), &step)).await;
        assert_eq!(kind, "execute", "{what}: {}", shown(&next.body));
        step = next.body["decision"]["body"].clone();
    }
    step
}

/// Every AI stage passes with a plain receipt in its role, to the end.
async fn ai_to_the_end(d: &mut Desktop<'_>, what: &str, start: &Resp) {
    let mut cur = Cursor::from_start(start);
    let mut step = start.body["directive"].clone();
    loop {
        let (kind, next) = d.step(what, &mut cur, as_role(receipt(&[]), &step)).await;
        match kind.as_str() {
            "execute" => step = next.body["decision"]["body"].clone(),
            "complete" => return,
            other => panic!("{what}: {other}: {}", shown(&next.body)),
        }
    }
}

/// The Desktop cycle with a fan-out of two, an interrupted client's resume,
/// an approval answered `auto` with a 4000-character answer, and a skip
/// answered by the user (as real_cell_contract's step 3).
async fn desktop_cycle(d: &mut Desktop<'_>, start: &Resp) {
    const W: &str = "desktop-issue-cycle";
    let mut root = Cursor::from_start(start);
    assert_eq!(root.stage, "plan", "{}", shown(&start.body));
    let resumed = d
        .respond(
            &format!("{W} interrupted"),
            json!({"run_token": root.run_token, "resume_state": "interrupted",
                   "client_request_id": "desktop-clients-interrupt"}),
        )
        .await;
    ok(W, &resumed);
    assert_eq!(root.apply(&resumed), "execute");
    let (kind, spawn) = d.step(W, &mut root, receipt(&["plan"])).await;
    assert_eq!(kind, "spawn_sub_workflows", "{}", shown(&spawn.body));
    let children = spawn.body["decision"]["body"]["children"]
        .as_array()
        .expect("children")
        .clone();
    assert_eq!(children.len(), 2, "{}", shown(&spawn.body));
    d.active(W).await;
    let mut summaries = Vec::new();
    for (n, child) in children.iter().enumerate() {
        let what = format!("{W} child {n}");
        let mut cur = child_cursor(child);
        assert_eq!(
            d.step(&what, &mut cur, receipt(&["patch"])).await.0,
            "execute"
        );
        assert_eq!(
            d.step(&what, &mut cur, receipt(&["test_report"])).await.0,
            "complete"
        );
        summaries.push(
            json!({"child_run_id": child["child_run_id"], "outcome": "completed",
                              "completion_proof": cur.run_token}),
        );
    }
    let mut join = receipt(&[]);
    join["child_summaries"] = json!(summaries);
    assert_eq!(d.step(W, &mut root, join).await.0, "execute");
    assert_eq!(root.stage, "verify");
    assert_eq!(
        d.step(W, &mut root, receipt(&["test_report"])).await.0,
        "execute"
    );
    assert_eq!(root.stage, "sync");
    let synced =
        json!({"status": "succeeded", "documents": [], "action_outcome": "done", "changed": false});
    assert_eq!(d.step(W, &mut root, synced).await.0, "execute");
    assert_eq!(root.stage, "review");
    assert_eq!(
        d.step(W, &mut root, receipt(&["review"])).await.0,
        "execute"
    );
    assert_eq!(root.stage, "push");
    let mut push = receipt(&[]);
    push["action_key"] = json!("push");
    push["action_outcome"] = json!("needs_approval");
    let (kind, wait) = d.step(W, &mut root, push).await;
    assert_eq!(kind, "await_human", "{}", shown(&wait.body));
    let wait_id = wait.body["decision"]["body"]["wait_id"].clone();
    let r = d
        .respond(
            &format!("{W} push approval"),
            json!({"run_token": root.run_token, "wait_id": wait_id, "choice": "approve",
                   "answered_by": "auto", "answer": "a".repeat(4000),
                   "client_request_id": "desktop-clients-push"}),
        )
        .await;
    ok(W, &r);
    assert_eq!(root.apply(&r), "execute");
    let mut done = receipt(&[]);
    done["action_key"] = json!("push");
    done["action_outcome"] = json!("done");
    assert_eq!(d.step(W, &mut root, done).await.0, "execute");
    assert_eq!(root.stage, "open_pull_request");
    let mut pr = receipt(&[]);
    pr["action_key"] = json!("open_pull_request");
    pr["action_outcome"] = json!("needs_approval");
    let (kind, wait) = d.step(W, &mut root, pr).await;
    assert_eq!(kind, "await_human", "{}", shown(&wait.body));
    let wait_id = wait.body["decision"]["body"]["wait_id"].clone();
    let r = d
        .respond(
            &format!("{W} pull request"),
            json!({"run_token": root.run_token, "wait_id": wait_id, "choice": "skip",
                   "answered_by": "user", "answer": "merge locally instead"}),
        )
        .await;
    ok(W, &r);
    assert_eq!(root.apply(&r), "execute");
    assert_eq!(root.stage, "merge");
    let mut merged = receipt(&[]);
    merged["action_key"] = json!("merge");
    merged["action_outcome"] = json!("done");
    let (kind, end) = d.step(W, &mut root, merged).await;
    assert_eq!(kind, "complete", "{}", shown(&end.body));
    assert_eq!(end.body["decision"]["body"]["outcome"], "succeeded");
    let events =
        d.c.post("/v1/workflows/events", json!({"run_token": root.run_token}))
            .await;
    d.keep(&format!("{W}: events"), &events);
    ok(W, &events);
}

/// `sort-out`: `try` fails into the ask the Orchestrator may answer; `auto`
/// on `stop` (the person's) is refused, `auto` on `again` taken; then both
/// stages pass.
async fn sort_out(d: &mut Desktop<'_>, start: &Resp) {
    const W: &str = "sort-out";
    let mut cur = Cursor::from_start(start);
    let failed = as_role(
        json!({"status": "failed", "documents": []}),
        &start.body["directive"],
    );
    let (kind, wait) = d.step(W, &mut cur, failed).await;
    assert_eq!(kind, "await_human", "{}", shown(&wait.body));
    let wait_id = wait.body["decision"]["body"]["wait_id"].clone();
    let refused = d
        .respond(
            &format!("{W} auto stop"),
            json!({"run_token": cur.run_token, "wait_id": wait_id, "choice": "stop",
                   "answered_by": "auto", "client_request_id": "desktop-clients-stop"}),
        )
        .await;
    assert_eq!(
        refused.status,
        StatusCode::BAD_REQUEST,
        "{}",
        shown(&refused.body)
    );
    let taken = d
        .respond(
            &format!("{W} auto again"),
            json!({"run_token": cur.run_token, "wait_id": wait_id, "choice": "again",
                   "answered_by": "auto", "client_request_id": "desktop-clients-again"}),
        )
        .await;
    ok(W, &taken);
    assert_eq!(cur.apply(&taken), "execute", "{}", shown(&taken.body));
    let mut step = taken.body["decision"]["body"].clone();
    loop {
        let (kind, next) = d.step(W, &mut cur, as_role(receipt(&[]), &step)).await;
        match kind.as_str() {
            "execute" => step = next.body["decision"]["body"].clone(),
            "complete" => return,
            other => panic!("{W}: {other}: {}", shown(&next.body)),
        }
    }
}

/// `plan`: one step with two calls after the model's turn, both done.
async fn plan(d: &mut Desktop<'_>, start: &Resp) {
    let mut cur = Cursor::from_start(start);
    let mut done = as_role(receipt(&[]), &start.body["directive"]);
    done["calls"] = json!([{"id": "call-0", "status": "done"}, {"id": "call-1", "status": "done"}]);
    let (kind, end) = d.step("plan", &mut cur, done).await;
    assert_eq!(kind, "complete", "{}", shown(&end.body));
}

/// `spec`: a draft, then a panel of three that approves by majority.
async fn spec(d: &mut Desktop<'_>, start: &Resp) {
    let mut cur = Cursor::from_start(start);
    let (kind, vote) = d
        .step(
            "spec",
            &mut cur,
            as_role(receipt(&[]), &start.body["directive"]),
        )
        .await;
    assert_eq!(kind, "execute", "{}", shown(&vote.body));
    let mut voted = as_role(receipt(&[]), &vote.body["decision"]["body"]);
    voted["result"] = json!("approved");
    voted["votes"] = json!({"approved": 2, "rejected": 1, "undecided": 0});
    let (kind, end) = d.step("spec", &mut cur, voted).await;
    assert_eq!(kind, "complete", "{}", shown(&end.body));
}

/// `split-work`: two targets, a child flow for each, then the fan-in.
async fn split_work(d: &mut Desktop<'_>, start: &Resp) {
    const W: &str = "split-work";
    let mut parent = Cursor::from_start(start);
    let mut listed = as_role(receipt(&[]), &start.body["directive"]);
    listed["targets"] = json!(2);
    let (kind, spawn) = d.step(W, &mut parent, listed).await;
    assert_eq!(kind, "spawn_sub_workflows", "{}", shown(&spawn.body));
    let children = spawn.body["decision"]["body"]["children"]
        .as_array()
        .expect("children")
        .clone();
    assert_eq!(children.len(), 2, "{}", shown(&spawn.body));
    d.active(W).await;
    let mut summaries = Vec::new();
    let mut items = Vec::new();
    for (n, child) in children.iter().enumerate() {
        let mut cur = child_cursor(child);
        let (kind, end) = d
            .step(
                &format!("{W} child {n}"),
                &mut cur,
                as_role(receipt(&[]), &child["directive"]),
            )
            .await;
        assert_eq!(kind, "complete", "{}", shown(&end.body));
        summaries.push(
            json!({"child_run_id": child["child_run_id"], "outcome": "completed",
                              "completion_proof": end.body["run_token"]}),
        );
        items.push(json!({"id": child["target"], "status": "succeeded"}));
    }
    let mut fan_in = receipt(&[]);
    fan_in["child_summaries"] = json!(summaries);
    fan_in["items"] = json!(items);
    let (kind, end) = d.step(W, &mut parent, fan_in).await;
    assert_eq!(kind, "complete", "{}", shown(&end.body));
}

/// `file-issues` and `publish-release`: the AI stages pass, and the call on
/// the earlier stage's list is reported done.
async fn data_call(d: &mut Desktop<'_>, workflow: &str, call_stage: &str, start: &Resp) {
    let mut cur = Cursor::from_start(start);
    ai_steps_to(
        d,
        workflow,
        &mut cur,
        start.body["directive"].clone(),
        call_stage,
    )
    .await;
    let mut done = receipt(&[]);
    done["action_outcome"] = json!("done");
    let (kind, end) = d.step(workflow, &mut cur, done).await;
    assert_eq!(kind, "complete", "{workflow}: {}", shown(&end.body));
}

/// A `desktop-coding` receipt for `stage` (elsa_cells.rs `coding_receipt`).
fn coding_receipt(stage: &str) -> Value {
    const RED_TESTS: &str = "7e57000000000000000000000000000000000000000000000000000000000001";
    let checks: &[&str] = match stage {
        "design" => &[
            "conventions",
            "error_handling",
            "logging",
            "observability",
            "data",
        ],
        "red" => &[
            "acceptance",
            "edge_cases",
            "invalid_input",
            "failure_paths",
            "logs_traces",
        ],
        "green" => &["red_tests_pass", "design_followed"],
        "refactor" => &["behaviour_kept"],
        "verify" => &["build", "tests", "lint", "run", "logs", "traces", "data"],
        "self_review" => &[
            "error_handling",
            "logging",
            "traces",
            "data",
            "tests",
            "docs",
            "config",
        ],
        other => panic!("no desktop-coding stage {other}"),
    };
    let checks: Vec<Value> = checks
        .iter()
        .map(|id| json!({"id": id, "status": "done", "evidence": format!("ran the project's command for {id}: ok")}))
        .collect();
    let mut r = receipt(match stage {
        "design" => &["plan"],
        "red" => &["test_report"],
        "self_review" => &["summary", "test_report"],
        _ => &[],
    });
    let obj = r.as_object_mut().expect("receipt object");
    for key in ["tests_passed", "lint_passed", "review_approved"] {
        obj.remove(key);
    }
    let mut coding = json!({"checks": checks});
    match stage {
        "red" => {
            obj.insert("tests_passed".into(), json!(false));
            obj.insert("action_outcome".into(), json!("done"));
            coding["tests_written"] = json!(3);
            coding["tests_failed"] = json!(3);
            coding["fail_reason"] = json!("assertion");
            coding["red_tests_sha256"] = json!(RED_TESTS);
        }
        "green" | "refactor" => {
            obj.insert("tests_passed".into(), json!(true));
            obj.insert("action_outcome".into(), json!("done"));
            coding["red_tests_sha256"] = json!(RED_TESTS);
        }
        "verify" => {
            obj.insert("tests_passed".into(), json!(true));
            obj.insert("lint_passed".into(), json!(true));
        }
        "self_review" => {
            obj.insert("tests_passed".into(), json!(true));
            obj.insert("review_approved".into(), json!(true));
        }
        _ => {}
    }
    obj.insert("coding".into(), coding);
    r
}

/// A dev run of `desktop-coding`, stage by stage, to its end.
async fn desktop_coding(d: &mut Desktop<'_>, start: &Resp) {
    const W: &str = "desktop-coding";
    let mut cur = Cursor::from_start(start);
    let stages = [
        "design",
        "red",
        "green",
        "refactor",
        "verify",
        "self_review",
    ];
    for (i, stage) in stages.iter().enumerate() {
        assert_eq!(cur.stage, *stage, "{W}");
        let (kind, r) = d.step(W, &mut cur, coding_receipt(stage)).await;
        let want = if i + 1 == stages.len() {
            "complete"
        } else {
            "execute"
        };
        assert_eq!(kind, want, "{W} after {stage}: {}", shown(&r.body));
    }
}

/// Made-up documents of `kinds`, as a stage reports them.
fn documents(kinds: &[&str]) -> Value {
    json!(kinds
        .iter()
        .map(|k| json!({"kind": k, "sha256": digest(k), "byte_len": 10, "summary": format!("{k} done")}))
        .collect::<Vec<_>>())
}

/// Every check of `checks` done, with one command, as `debug.checks`.
fn debug_checks(checks: &[&str]) -> Value {
    json!(checks
        .iter()
        .map(|c| json!({"check": c, "status": "done", "commands": 1}))
        .collect::<Vec<_>>())
}

/// `desktop-requirements` in a run context: assess (`proceed`), write, the
/// approval answered `approve` by the user, and the hand-off it ends with.
/// The receipts have the shape the flow runner's dry run reports.
async fn desktop_requirements(d: &mut Desktop<'_>, start: &Resp) {
    const W: &str = "desktop-requirements";
    let mut cur = Cursor::from_start(start);
    assert_eq!(cur.stage, "assess", "{W}: {}", shown(&start.body));
    let assessed = json!({"status": "succeeded", "documents": [],
                          "requirements": {"verdict": "proceed", "cause_unknown": false}});
    let (kind, r) = d.step(W, &mut cur, assessed).await;
    assert_eq!(kind, "execute", "{W} after assess: {}", shown(&r.body));
    assert_eq!(cur.stage, "write", "{W}");
    let written = json!({"status": "succeeded", "documents": documents(&["plan"])});
    let (kind, wait) = d.step(W, &mut cur, written).await;
    assert_eq!(
        kind,
        "await_human",
        "{W} after write: {}",
        shown(&wait.body)
    );
    let body = &wait.body["decision"]["body"];
    assert_eq!(body["stage_id"], "approve", "{}", shown(&wait.body));
    let r = d
        .respond(
            &format!("{W} approval"),
            json!({"run_token": cur.run_token, "wait_id": body["wait_id"], "choice": "approve",
                   "answered_by": "user"}),
        )
        .await;
    ok(W, &r);
    assert_eq!(cur.apply(&r), "complete", "{W}: {}", shown(&r.body));
    assert_eq!(
        r.body["decision"]["body"]["next_workflow_id"],
        "desktop-issue-cycle",
        "{W}: {}",
        shown(&r.body)
    );
}

/// A `desktop-debug` receipt for `stage`, the shape the flow runner's dry
/// run reports: the bug reproduced, its first hypothesis confirmed, the fix
/// reviewed.
fn debug_receipt(stage: &str) -> Value {
    let (docs, extra): (&[&str], Value) = match stage {
        "intake" => (
            &["summary"],
            json!({"debug": {"verdict": "ready", "environment": "local"}}),
        ),
        "gather" => (
            &["summary"],
            json!({"debug": {"checks": debug_checks(&["logs", "data", "config", "changes", "traces"]),
                             "evidence": "enough"}}),
        ),
        "reproduce" => (
            &["test_report"],
            json!({"debug": {"reproduced": true, "checks": debug_checks(&["repro"])}}),
        ),
        "hypothesize" => (
            &["summary"],
            json!({"debug": {"hypotheses": [{"id": "h1", "rank": 1}]}}),
        ),
        "experiment" => (
            &["summary"],
            json!({"debug": {"results": [{"id": "h1", "result": "confirmed", "predicted": true, "variables": 1}],
                             "instrumentation_added": false}}),
        ),
        "root_cause" => (
            &["summary"],
            json!({"debug": {"sections": ["cause", "evidence", "ruled_out", "blast_radius",
                                          "instrumentation", "observability_followups"]}}),
        ),
        "root_cause_review" | "review" => (&[], json!({"review_approved": true})),
        "fix" => (
            &["patch", "test_report"],
            json!({"tests_passed": true,
                   "debug": {"repro_passed": true, "instrumentation": "removed",
                             "checks": debug_checks(&["error_handling", "logging", "tracing",
                                                      "regression_test", "failure_path_tests"])}}),
        ),
        "verify" => (
            &["summary"],
            json!({"tests_passed": true, "lint_passed": true,
                   "debug": {"repro_passed": true, "masking": [], "matches_root_cause": true,
                             "checks": debug_checks(&["repro", "logs", "data", "traces"])}}),
        ),
        other => panic!("no desktop-debug stage {other}"),
    };
    let mut r = json!({"status": "succeeded", "documents": documents(docs)});
    for (k, v) in extra.as_object().expect("receipt fields") {
        r[k] = v.clone();
    }
    r
}

/// A dev run of `desktop-debug`, stage by stage, to its end.
async fn desktop_debug(d: &mut Desktop<'_>, start: &Resp) {
    const W: &str = "desktop-debug";
    let mut cur = Cursor::from_start(start);
    let stages = [
        "intake",
        "gather",
        "reproduce",
        "hypothesize",
        "experiment",
        "root_cause",
        "root_cause_review",
        "fix",
        "verify",
        "review",
    ];
    for (i, stage) in stages.iter().enumerate() {
        assert_eq!(cur.stage, *stage, "{W}");
        let (kind, r) = d.step(W, &mut cur, debug_receipt(stage)).await;
        let want = if i + 1 == stages.len() {
            "complete"
        } else {
            "execute"
        };
        assert_eq!(kind, want, "{W} after {stage}: {}", shown(&r.body));
    }
}

/// The ids a catalog answer lists.
fn listed(r: &Resp) -> Vec<String> {
    let entries = r.body["workflows"]
        .as_array()
        .or_else(|| r.body["flows"].as_array())
        .unwrap_or_else(|| panic!("no catalog list: {}", shown(&r.body)));
    entries
        .iter()
        .filter(|e| e["available"] != false)
        .filter_map(|e| e["workflow_id"].as_str().or_else(|| e["id"].as_str()))
        .map(str::to_string)
        .collect()
}

async fn one_variant(d: &mut Desktop<'_>, engine: u32) {
    let catalog = d.catalog().await;
    ok("catalog", &catalog);
    let ids = listed(&catalog);
    eprintln!(
        ">>> Desktop clients: {}: the catalog lists {ids:?}",
        d.v.name
    );
    // Exactly the variant's listing (the catalog's order), and each id one
    // the test drives (FLOWS): a newly listed flow cannot go undriven.
    assert_eq!(ids, d.v.catalog, "{}: {}", d.v.name, shown(&catalog.body));
    for id in &ids {
        assert!(
            FLOWS.contains(&id.as_str()),
            "{}: {id} is listed and the test does not drive it",
            d.v.name
        );
    }
    for w in FLOWS {
        if let Some((_, since)) = NEWER.iter().find(|(id, _)| *id == w) {
            if engine < *since {
                continue;
            }
            assert!(
                !ids.iter().any(|i| i == w),
                "{}: {w} is listed for a client without its capability",
                d.v.name
            );
        }
        let in_catalog = CODED.contains(&w) || ids.iter().any(|i| i == w);
        let first_issue = if w == "desktop-issue-cycle" {
            docs_task(&["fanout:2"])
        } else {
            issue()
        };
        let in_context = d.v.every_start_in_context || CONTEXT_FLOWS.contains(&w);
        let start = d.start(w, w, first_issue, in_context).await;
        if in_catalog && DESKTOP_ONLY_FILES.contains(&w) && !in_context {
            eprintln!(
                ">>> Desktop clients: {}: {w} (Desktop-only file flow) started without a run context: HTTP {} {}",
                d.v.name,
                start.status.as_u16(),
                shown(&start.body)
            );
            assert_eq!(
                start.status,
                StatusCode::BAD_REQUEST,
                "{}",
                shown(&start.body)
            );
            // The whole answer, exactly: the cell's code, as the gateway
            // passes it on.
            assert_eq!(
                start.body,
                json!({"code": "bad_request", "message": "bad request: invalid_run_context"}),
                "{}",
                shown(&start.body)
            );
            // The same flow in a run context, protocol v2 (as start_listed
            // in elsa_cells.rs), run through to its end.
            let label = format!("{w} (in a run context)");
            let started = d.start(&label, w, issue(), true).await;
            ok(&label, &started);
            ai_to_the_end(d, &label, &started).await;
            eprintln!(
                ">>> Desktop clients: {}: {label} driven to its end",
                d.v.name
            );
            continue;
        }
        if !in_catalog {
            eprintln!(
                ">>> Desktop clients: {}: {w} not listed; start HTTP {} {}",
                d.v.name,
                start.status.as_u16(),
                start.body["code"]
            );
            assert!(
                start.status.is_client_error(),
                "{}: {w} is not listed but started: {}",
                d.v.name,
                shown(&start.body)
            );
            assert!(
                start.body.get("run_token").is_none(),
                "{}",
                shown(&start.body)
            );
            continue;
        }
        // Every listed flow starts, in every variant.
        assert_eq!(
            start.status,
            StatusCode::OK,
            "{}: {w} is listed but its start is HTTP {}: {}",
            d.v.name,
            start.status.as_u16(),
            shown(&start.body)
        );
        match w {
            "desktop-issue-cycle" => {
                desktop_cycle(d, &start).await;
                // The hand-off from desktop-requirements: the same flow in a
                // run context, started and taken back.
                let w = "desktop-issue-cycle (hand-off)";
                let handed = d
                    .start(w, "desktop-issue-cycle", docs_task(&[]), true)
                    .await;
                ok(w, &handed);
                d.active(w).await;
                let r = d.cancel(w, &handed.body["run_token"]).await;
                ok(w, &r);
                eprintln!(
                    ">>> Desktop clients: {}: {w} started and cancelled",
                    d.v.name
                );
            }
            "local-notes" | "hold-notes" | "fix-and-check" | "spike" => {
                ai_to_the_end(d, w, &start).await
            }
            "sort-out" => sort_out(d, &start).await,
            "plan" => plan(d, &start).await,
            "spec" => spec(d, &start).await,
            "split-work" => split_work(d, &start).await,
            "file-issues" => data_call(d, w, "create", &start).await,
            "publish-release" => data_call(d, w, "publish", &start).await,
            "desktop-coding" => desktop_coding(d, &start).await,
            "desktop-debug" => desktop_debug(d, &start).await,
            "desktop-requirements" => desktop_requirements(d, &start).await,
            // Started and taken back: the test does not know its receipts.
            // Only (c) lists it (it needs data_calls and release_publish).
            "ship-release" => {
                d.active(w).await;
                let r = d.cancel(w, &start.body["run_token"]).await;
                ok(w, &r);
                eprintln!(
                    ">>> Desktop clients: {}: {w} started and cancelled",
                    d.v.name
                );
                continue;
            }
            other => panic!("{}: {other} is listed and has no driver", d.v.name),
        }
        eprintln!(">>> Desktop clients: {}: {w} driven to its end", d.v.name);
    }
    d.active("end").await;
}

#[tokio::test]
#[ignore = "requires the compose cells with the contract store (run.sh)"]
async fn real_cell_desktop_clients() {
    let tenant = std::env::var("CELL_CONTRACT_TENANT").unwrap_or_else(|_| "desktop-clients".into());
    let engine: u32 = std::env::var("CELL_CONTRACT_CELL_ENGINE")
        .expect("CELL_CONTRACT_CELL_ENGINE (run.sh sets it)")
        .parse()
        .expect("CELL_CONTRACT_CELL_ENGINE is a number");
    let h = contract_gateway();
    let mut all = String::new();
    for (n, v) in VARIANTS.iter().enumerate() {
        let c = h.client(&tenant, &format!("desktop-client-{n}")).await;
        let mut d = Desktop {
            c,
            v,
            t: Transcript {
                out: String::new(),
                tenant: tenant.clone(),
            },
        };
        one_variant(&mut d, engine).await;
        if v.fixed_answers {
            all.push_str(&d.t.out);
        }
    }
    let lines = all.lines().count();
    eprintln!(">>> Desktop clients: {lines} answers kept");
    if let Ok(path) = std::env::var("CELL_CONTRACT_TRANSCRIPT") {
        std::fs::write(&path, all).expect("write the transcript");
    }
}

#[test]
#[should_panic(expected = "receipt_chain_hash is not 64 lowercase hex digits")]
fn a_receipt_chain_hash_that_is_not_64_hex_digits_fails() {
    normalised(&json!({"receipt_chain_hash": "abc"}), "");
}

#[test]
fn the_compiled_text_is_kept_as_its_hash() {
    let brief = format!(
        "# Debug: intake\n\nUse the made-up `some-prompt` prompt.\n\n{}\nAfter.",
        watermark::render(0x1234_5678)
    );
    let body = json!({"directive": {"compiled_brief": brief,
        "acceptance_checks": ["one check", "two checks"],
        "prompt": {"parts": [{"text": "a made-up prompt"}]}}});
    let n = normalised(&body, "tenant-x");
    let d = &n["directive"];
    let want = format!(
        "sha256:{}",
        digest("# Debug: intake\n\nUse the made-up `some-prompt` prompt.\n\n<working agreements>\n\nAfter.")
    );
    assert_eq!(d["compiled_brief"], json!(want));
    assert_eq!(
        d["acceptance_checks"],
        json!([
            format!("sha256:{}", digest("one check")),
            format!("sha256:{}", digest("two checks"))
        ])
    );
    assert_eq!(d["prompt"]["parts"][0]["text"], "a made-up prompt");
    // Another seat's watermark gives the same hash.
    let other = json!({"directive": {"compiled_brief": brief.replace(
        &watermark::render(0x1234_5678),
        &watermark::render(0x8765_4321),
    )}});
    assert_eq!(
        normalised(&other, "tenant-x")["directive"]["compiled_brief"],
        json!(want)
    );
}

#[test]
fn normalising_keeps_what_the_answer_says() {
    let body = json!({
        "run_token": "abc.def",
        "child_run_id": "run-1b4e28ba-2fa1-11d2-883f-0016d3cca427",
        "expires_at_ms": 1_766_000_000_000u64,
        "step_seq": 3,
        "at": "2026-12-23T10:11:12.123Z",
        "wait_id": "w_9f86d081884c7d659a2feaa0c55ad015",
        "tenant": "dc-head",
        "stage_id": "open_pull_request",
        "brief": format!("Do it.\n{}Done when: x", watermark::render(7)),
    });
    let n = normalised(&body, "dc-head");
    assert_eq!(n["run_token"], "<token>");
    assert_eq!(n["child_run_id"], "run-<id>");
    assert_eq!(n["expires_at_ms"], "<ms>");
    assert_eq!(n["step_seq"], 3);
    assert_eq!(n["at"], "<time>");
    assert_eq!(n["wait_id"], "w_<id>");
    assert_eq!(n["tenant"], "<tenant>");
    assert_eq!(n["stage_id"], "open_pull_request");
    assert_eq!(n["brief"], "Do it.\n<working agreements>\nDone when: x");
    assert_eq!(
        canonical(&json!({"b": 1, "a": {"d": 2, "c": [3]}})),
        r#"{"a":{"c":[3],"d":2},"b":1}"#
    );
}

/// The watermark block as the gateway renders it, with text on both sides:
/// only the block goes.
#[test]
fn the_watermark_block_alone_is_replaced() {
    let block = watermark::render(0xA5A5_5A5A);
    let brief = format!(
        "# Work order\n\nDo it.\n\n{block}\nDone when: the note names it.\n- a later bullet\n"
    );
    assert_eq!(
        without_watermark(&brief),
        (
            "# Work order\n\nDo it.\n\n<working agreements>\n\nDone when: the note names it.\n- a later bullet\n"
                .to_string(),
            1
        )
    );
    // Text right after the last bullet, and a block at the very end.
    assert_eq!(
        without_watermark(&format!("Do it.\n{block}Done when: x")).0,
        "Do it.\n<working agreements>\nDone when: x"
    );
    assert_eq!(
        without_watermark(&format!("Do it.\n\n{block}")).0,
        "Do it.\n\n<working agreements>\n"
    );
    // A text without the block is kept as it is, its own bullets and a
    // sentence about working agreements too.
    let plain = "Do it.\n- one\n- two\nWorking agreements are below.\n";
    assert_eq!(without_watermark(plain), (plain.to_string(), 0));
}

/// A block of any other shape than render's fails the test.
#[test]
fn a_watermark_block_of_another_shape_fails() {
    let block = watermark::render(0xA5A5_5A5A);
    let mut lines: Vec<&str> = block.split_inclusive('\n').collect();
    let fails = |text: String| std::panic::catch_unwind(|| without_watermark(&text)).is_err();
    // A bullet missing.
    let short: String = lines[..9].concat();
    assert!(fails(format!("Do it.\n{short}Done.")));
    // A bullet added after the eight.
    assert!(fails(format!("Do it.\n{block}- **Extra**: one more.\n")));
    // No blank line after the heading.
    let tight: String = [&lines[..1], &lines[2..]].concat().concat();
    assert!(fails(format!("Do it.\n{tight}")));
    // A changed bullet.
    lines[2] = "- **Scope**: anything at all.\n";
    assert!(fails(format!("Do it.\n{}", lines.concat())));
    // A stray heading with no block.
    assert!(fails(
        "Do it.\n## Working agreements\n\nNothing here.\n".to_string()
    ));
    assert!(fails("Do it.\nWorking agreements:\n- one\n".to_string()));
}

#[test]
#[should_panic(expected = "a compiled brief without exactly one watermark block")]
fn a_compiled_brief_without_the_block_fails() {
    normalised(&json!({"compiled_brief": "Do it."}), "");
}

/// Each rule replaces exactly its value, with the text on both sides kept.
#[test]
fn each_placeholder_replaces_only_its_value() {
    let t = "desktop-clients-head";
    // Tokens: the value only; the keys next to it, and keys that only start
    // with or hold "token", are kept.
    let n = normalised(
        &json!({"run_token": "a.b", "token_budget": 5, "tokens": 7, "next": "keep"}),
        t,
    );
    assert_eq!(
        canonical(&n),
        r#"{"next":"keep","run_token":"<token>","token_budget":5,"tokens":7}"#
    );
    // Tenant: inside a string, the text around it kept.
    assert_eq!(
        normalised(&json!("seat of desktop-clients-head, now"), t),
        "seat of <tenant>, now"
    );
    // Times: the time only, in text.
    assert_eq!(
        normalised(&json!("made at 2026-12-23T10:11:12.123+00:00, then"), t),
        "made at <time>, then"
    );
    assert_eq!(
        normalised(&json!("made at 2026-12-23T10:11:12Z."), t),
        "made at <time>."
    );
    // Clock milliseconds: only those keys, and 0 (no deadline) kept.
    let n = normalised(
        &json!({"expires_at_ms": 0, "made_at_ms": 1_798_017_789_667u64, "timeout_seconds": 120,
                "max_turns": 2_000_000_000_000u64}),
        t,
    );
    assert_eq!(
        canonical(&n),
        r#"{"expires_at_ms":0,"made_at_ms":"<ms>","max_turns":2000000000000,"timeout_seconds":120}"#
    );
    // UUIDs: in any string, the 36 characters only.
    assert_eq!(
        normalised(&json!("run 1b4e28ba-2fa1-11d2-883f-0016d3cca427 done"), t),
        "run <id> done"
    );
    assert_eq!(
        normalised(&json!("x-1b4e28ba-2fa1-11d2-883f-0016d3cca427-y"), t),
        "x-<id>-y"
    );
    // Random ids: only in an id key's value, only the random part; hashes
    // and names elsewhere, and short or wordy parts, are kept.
    let n = normalised(
        &json!({
            "wait_id": "w_9f86d081884c7d659a2feaa0c55ad015_open",
            "child_run_ids": ["cr-AbC123dEf456GhI789jK", "target-0"],
            "stage_id": "open_pull_request",
            "client_request_id": "desktop-clients-push",
            "sha256": "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08",
            "summary": "plan 9f86d081884c7d659a2feaa0c55ad015 done",
        }),
        t,
    );
    assert_eq!(n["wait_id"], "w_<id>_open");
    assert_eq!(n["child_run_ids"], json!(["cr-<id>", "target-0"]));
    assert_eq!(n["stage_id"], "open_pull_request");
    assert_eq!(n["client_request_id"], "desktop-clients-push");
    assert_eq!(
        n["sha256"],
        "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08"
    );
    assert_eq!(n["summary"], "plan 9f86d081884c7d659a2feaa0c55ad015 done");
    // A run's receipt chain hash: the value only.
    let n = normalised(
        &json!({"outcome": "succeeded",
                "receipt_chain_hash": "f07884b9cad748bfa39ed395f78d36b7146ac7c0d47cbee61cf7903af74374d4",
                "steps_executed": 2}),
        t,
    );
    assert_eq!(
        canonical(&n),
        r#"{"outcome":"succeeded","receipt_chain_hash":"<receipt_chain_hash>","steps_executed":2}"#
    );
    // The watermark in a stage prompt's part, not only in compiled_brief:
    // the block alone, the brief before it and the text after it kept.
    let n = normalised(
        &json!({"prompt": {"parts": [
            {"text": "Probe it.\nKeep the note short."},
            {"text": format!("Done when the note names it.\n{}After.", watermark::render(42))}
        ]}}),
        t,
    );
    assert_eq!(
        n["prompt"]["parts"],
        json!([{"text": "Probe it.\nKeep the note short."},
               {"text": "Done when the note names it.\n<working agreements>\nAfter."}])
    );
    // The per-seat values: the value only, the keys next to it kept.
    let n = normalised(
        &json!({"watermark_id": "wm_x", "directive_hash": "ab", "role": "developer"}),
        t,
    );
    assert_eq!(
        canonical(&n),
        r#"{"directive_hash":"<directive_hash>","role":"developer","watermark_id":"<watermark_id>"}"#
    );
}
