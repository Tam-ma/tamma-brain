//! Could the server have said this? A judge of its own for `blocks_pairs.rs`,
//! written from the text of the form (chapters 2, 7 and 8), not from the
//! gateway, and it uses nothing of it.
//!
//! It is given what the request knows (the message, and for a start what
//! `where` said just before) and an answer, and looks for a row of reports
//! that leads from the one to the other: by the blocks that are known here
//! and by blocks nobody has seen.
//!
//! What it doesn't look at:
//! - Whether what was sent and what `where` said are genuine. It takes both
//!   as they are, and measures the answer by them: by the run, flow, version
//!   and number, by the result and the fields of a report, and by what
//!   `where` said of the version (form version, piece, app parts, parts,
//!   settings, texts), of its block (the definition, its results and ends)
//!   and of which fields are that block's.
//! - For what the app uses one of its parts: any name may stand there, as
//!   long as the part it names is there.
//! - Which kinds of fields a form has. A declaration of a kind it doesn't
//!   know fits every value, also in form 4.0.
//! - Where the ways of a block lead, though they stand in its `routes`: so
//!   which block comes next, with which word a run ends, `ends_as_done` beyond
//!   its words, and what a counter stands at (`at_limit`).
//! - That a field begins with its default.
//! - That a block that asks never comes back. The app looks at that.
//! - What is inside a flow and only handed on: texts, steps, tools, actions,
//!   and of a declaration all but whether the values at hand fit it.
//! - Whether every part, setting and text that came is needed.
//! - The size of an answer, and how its JSON is written (a name twice, the
//!   depth): it is given a value.
//!
//! Two lengths aren't in the form. They are agreed between server and cell:
//! 20 characters for a form version, 32 bits for a piece.

use std::collections::BTreeSet;

use serde_json::{Map, Value};

type Fields = Map<String, Value>;
type Verdict = Result<(), &'static str>;

fn must(ok: bool, why: &'static str) -> Verdict {
    ok.then_some(()).ok_or(why)
}

fn object<'a>(v: &'a Value, why: &'static str) -> Result<&'a Fields, &'static str> {
    v.as_object().ok_or(why)
}

// ---- Chapter 2: names, blocks -----------------------------------------------

fn is_name(v: &Value) -> bool {
    let s = v.as_str().unwrap_or_default();
    let small = |c: char| c.is_ascii_lowercase();
    s.len() <= 64
        && s.starts_with(small)
        && s.chars()
            .all(|c| small(c) || c.is_ascii_digit() || c == '_')
}

/// A list of names, no word twice.
fn names(v: &Value) -> Option<BTreeSet<&str>> {
    let list = v.as_array()?;
    let set: BTreeSet<&str> = list
        .iter()
        .filter(|v| is_name(v))
        .filter_map(Value::as_str)
        .collect();
    (set.len() == list.len()).then_some(set)
}

fn is_run_id(v: &Value) -> bool {
    let parts: Vec<&str> = v.as_str().unwrap_or_default().split('-').collect();
    let hex = |s: &&str| {
        s.chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
    };
    parts.iter().map(|s| s.len()).eq([8, 4, 4, 4, 12]) && parts.iter().all(hex)
}

/// All that `keys` name, wherever they stand. Below these fields a key is a
/// word of the flow.
fn named(v: &Value, keys: &[&str], words: bool) -> BTreeSet<String> {
    const WORDS: &str = "routes loops set means opens takes_words needs options words lines";
    match v {
        Value::Array(l) => l.iter().flat_map(|v| named(v, keys, false)).collect(),
        Value::Object(o) => o
            .iter()
            .flat_map(|(k, v)| match v.as_str() {
                Some(s) if !words && keys.contains(&k.as_str()) => BTreeSet::from([s.to_string()]),
                _ => named(v, keys, !words && WORDS.split(' ').any(|w| w == k)),
            })
            .collect(),
        _ => BTreeSet::new(),
    }
}

// ---- Chapter 7: state -------------------------------------------------------

/// The four types, told by the value. A run id can be "nothing yet".
fn kind(v: &Value) -> Option<&'static str> {
    match v {
        Value::Null => Some("id"),
        Value::Bool(_) => Some("bool"),
        Value::Number(n) => {
            let n = n.as_i64()?;
            (0..1 << 31).contains(&n).then_some("number")
        }
        v if is_run_id(v) => Some("id"),
        v if is_name(v) => Some("word"),
        _ => None,
    }
}

fn allowed(declared: &Value, v: &Value) -> bool {
    let whole = |k: &str| declared[k].as_i64();
    match declared["type"].as_str() {
        Some("number") => {
            let (Some(min), Some(max), Some(v)) = (whole("min"), whole("max"), v.as_i64()) else {
                return false;
            };
            min <= v && v <= max
        }
        Some("word") => declared["values"]
            .as_array()
            .is_some_and(|words| words.iter().all(is_name) && words.contains(v)),
        Some(t @ ("bool" | "id")) => kind(v) == Some(t),
        // Of a later form: nobody here can say.
        _ => is_name(&declared["type"]),
    }
}

/// No value that is known is one its declaration doesn't allow.
fn fit(declared: &Fields, values: &Fields) -> Verdict {
    let bad = |(k, d)| values.get(k).is_some_and(|v| !allowed(d, v));
    must(
        !declared.iter().any(bad),
        "a value its declaration doesn't allow",
    )
}

// ---- Chapter 8: an answer by itself -----------------------------------------

fn fields_of(a: &Value) -> Fields {
    let fields = a["definition"]["state"].as_object();
    fields.cloned().unwrap_or_default()
}

fn whole(a: &Value) -> Verdict {
    let all = object(a, "no object")?;
    let open = !all.contains_key("ended");
    let mut keys = BTreeSet::from(["run_id", "flow", "version", "number", "state"]);
    if open {
        keys.extend(["block", "form_version", "piece", "definition", "parts"]);
        keys.extend(["settings", "texts", "app_parts", "ends_as_done", "at_limit"]);
    } else {
        keys.insert("ended");
    }
    must(
        all.keys().map(String::as_str).eq(keys),
        "a field too many or too few",
    )?;
    let number = a["number"].as_i64().unwrap_or_default();
    must((1..1 << 31).contains(&number), "no number of a block")?;
    let state = object(&a["state"], "no state")?;
    must(
        state
            .iter()
            .all(|(k, v)| is_name(&Value::from(k.as_str())) && kind(v).is_some()),
        "no value of a state",
    )?;
    if !open {
        return must(is_name(&a["ended"]), "no word for an end");
    }

    // The block as it is in the flow file.
    let block = object(&a["definition"], "no block")?;
    must(is_name(&a["block"]), "no name")?;
    must(
        block.get("stage_id") == Some(&a["block"]),
        "a block of another name",
    )?;
    let options = names(&a["definition"]["options"]).ok_or("no results")?;
    let routes = object(&a["definition"]["routes"], "no ways")?;
    must(
        !options.is_empty()
            && routes
                .keys()
                .map(String::as_str)
                .eq(options.iter().copied()),
        "not one way for each result",
    )?;
    let inside = a["definition"]["inside"]["stages"].as_array();
    must(
        inside.is_some_and(|s| !s.is_empty() && s.iter().all(Value::is_object)),
        "nothing inside",
    )?;
    let fields = object(&a["definition"]["state"], "no fields")?;
    must(
        fields
            .iter()
            .all(|(k, d)| is_name(&Value::from(k.as_str())) && is_name(&d["type"])),
        "no declaration",
    )?;
    must(
        fields.keys().all(|k| state.contains_key(k)),
        "a field that isn't in the state",
    )?;
    fit(fields, state)?;

    // What comes with it.
    let version = a["form_version"].as_str().unwrap_or_default();
    let digits = |n: &str| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit());
    must(
        version.len() <= 20 && version.split('.').all(digits),
        "no version of a form",
    )?;
    let piece = a["piece"].as_u64().unwrap_or_default();
    must((1..1 << 32).contains(&piece), "no piece")?;
    must(
        version != "4.0" || options.contains("stopped") && !options.contains("cancelled"),
        "every block has `stopped`, and none has the server's own word",
    )?;
    let done = names(&a["ends_as_done"]).ok_or("no list of ends")?;
    must(
        !done.contains("stopped") && done.is_subset(&options),
        "an end that is no result",
    )?;
    must(names(&a["at_limit"]).is_some(), "no list of counters")?;
    let has = |k: &str| a[k].as_object().ok_or("nothing came along");
    let (parts, settings, texts) = (has("parts")?, has("settings")?, has("texts")?);
    let part = |k: &str| k == "beside" || k == "none" || parts.contains_key(k);
    must(
        has("app_parts")?
            .values()
            .all(|v| v.as_str().is_some_and(part)),
        "a part of the app that didn't come along",
    )?;
    if version == "4.0" {
        let inside = std::iter::once(&a["definition"]["inside"]).chain(parts.values());
        for v in inside {
            must(
                named(v, &["part", "on_failed"], false)
                    .iter()
                    .all(|k| part(k))
                    && named(v, &["setting"], false)
                        .iter()
                        .all(|k| settings.contains_key(k))
                    && named(v, &["question"], false)
                        .iter()
                        .all(|k| texts.contains_key(k)),
                "something the block needs didn't come along",
            )?;
        }
    }
    Ok(())
}

// ---- Chapters 7 and 8: from one place of a run to another ---------------------

/// One who reports: a block known here, or one nobody has seen.
#[derive(Clone, Copy, PartialEq)]
enum Who {
    /// The first report since then is its.
    First,
    /// The block that is open in the answer, if it is another one and its
    /// report can have let the run go on.
    Now,
    Unseen,
}

/// Whether the run can go on after a report of this block. `stopped` only
/// ends it, and changes no field.
fn goes_on(block: &Value) -> bool {
    let results = names(&block["definition"]["options"]).unwrap_or_default();
    results.iter().any(|r| *r != "stopped")
}

/// Every row of `n` reports. Which ways lead from one to the next, nobody
/// here can say. More than three bring no new set of reporters.
fn rows(n: i64, now: bool) -> Vec<Vec<Who>> {
    let mut all = vec![Vec::new()];
    for _ in 0..n.min(3) {
        let who = [Some(Who::First), now.then_some(Who::Now), Some(Who::Unseen)];
        all = all
            .iter()
            .flat_map(|row| {
                who.iter().flatten().map(|w| {
                    let mut row = row.clone();
                    row.push(*w);
                    row
                })
            })
            .collect();
    }
    all
}

/// Whether there is a row of `n` reports after the first one that changes
/// exactly these: a block reports always all its fields and only them, each
/// with any value it can have, and a field belongs to one block. One unseen
/// block can have any fields that nobody here has.
fn reachable(changed: &[Who], n: i64, now: bool) -> bool {
    rows(n, now)
        .iter()
        .any(|row| changed.iter().all(|w| row.contains(w)))
}

/// Both answers have a block: what belongs to the version.
fn one_version(b: &Value, a: &Value) -> Verdict {
    for k in ["form_version", "piece", "app_parts"] {
        must(b[k] == a[k], "another version")?;
    }
    let same = b["block"] == a["block"];
    for k in ["parts", "settings", "texts"] {
        let (b, a) = (object(&b[k], "")?, object(&a[k], "")?);
        must(
            b.iter().all(|(k, v)| a.get(k).map_or(!same, |w| w == v))
                && (!same || a.len() == b.len()),
            "another part, setting or text of the version",
        )?;
    }
    must(
        !same || (b["definition"] == a["definition"] && b["ends_as_done"] == a["ends_as_done"]),
        "another block of that name",
    )
}

/// Whether the server can say `after`: to a start, when it said `before` to
/// `where` in the same request, or to a report.
pub fn possible(message: &str, send: &Value, before: Option<&Value>, after: &Value) -> Verdict {
    whole(after)?;
    let known = before.unwrap_or(send);
    must(after["run_id"] == send["run_id"], "another run")?;
    must(
        after["flow"] == send["flow"] && after["flow"] == known["flow"],
        "another flow",
    )?;
    must(after["version"] == known["version"], "another version")?;

    let (state, now) = (object(&after["state"], "")?, fields_of(after));
    let values = object(&known["state"], "")?;
    let ahead =
        after["number"].as_i64().unwrap_or_default() - known["number"].as_i64().unwrap_or_default();
    must(ahead >= 0, "a run never goes back")?;
    let ended = after["ended"].as_str();
    let by_person = ended == Some("cancelled");
    // One report for each number, and the one that ended it. A person ends a
    // run without one.
    let reports = ahead + i64::from(ended.is_some() && !by_person);
    let own: Fields = match message {
        "start" => {
            let inputs = object(&send["inputs"], "")?;
            must(
                !inputs.keys().any(|k| state.contains_key(k)),
                "an input in the state",
            )?;
            if known.get("ended").is_some() || (reports == 0 && !by_person) {
                return must(after == known, "nothing can have happened to it");
            }
            must(
                state.keys().eq(values.keys()),
                "the names in a state never change",
            )?;
            // Only a result out of `ends_as_done` ends it with another word.
            let done = known["ends_as_done"].as_array();
            must(
                ahead > 0 || ended == Some("stopped") || by_person || done != Some(&Vec::new()),
                "no result of this block ends it so",
            )?;
            if ended.is_none() {
                one_version(known, after)?;
            }
            fit(&fields_of(known), state)?;
            if !goes_on(known) {
                return must(
                    ahead == 0 && (ended == Some("stopped") || by_person) && state == values,
                    "its only result ends the run there and changes nothing",
                );
            }
            fields_of(known)
        }
        "report" => {
            let number = send["number"].as_i64().unwrap_or_default();
            must(number > 0, "no block was handed out with that number")?;
            // The end came first: nobody looked at the report.
            if by_person && ahead == 0 {
                return Ok(());
            }
            must(reports > 0, "the report was taken, so it isn't open there")?;
            must(
                send["result"] != "cancelled",
                "the server's own word: no block has that result",
            )?;
            if send["result"] == "stopped" {
                return must(
                    ended == Some("stopped") && ahead == 0 && values.is_empty(),
                    "`stopped` ends the run there and has no values",
                );
            }
            must(
                values.keys().all(|k| state.contains_key(k)),
                "a reported field is gone",
            )?;
            if after["block"] == send["block"] {
                let results = names(&after["definition"]["options"]).unwrap_or_default();
                must(
                    send["result"].as_str().is_some_and(|r| results.contains(r)),
                    "it doesn't have that result",
                )?;
                must(
                    values.keys().eq(now.keys()),
                    "it doesn't report these fields",
                )?;
            }
            values.clone()
        }
        m => panic!("no pair of {m}"),
    };
    fit(&now, values)?;
    let another = after.get("block").is_some_and(|b| *b != known["block"]);
    must(
        !another || !now.keys().any(|k| own.contains_key(k)),
        "a field of two blocks",
    )?;

    // What the first report brought: to a report, its values. To a start
    // nobody knows, so the block's own fields can be anything.
    let mut changed = Vec::new();
    for (k, was) in values {
        let is = &state[k];
        must(kind(was) == kind(is), "a value of another kind")?;
        if was != is {
            changed.push(match (own.contains_key(k), now.contains_key(k)) {
                (true, _) if message == "start" => continue,
                (true, _) => Who::First,
                (false, true) => Who::Now,
                (false, false) => Who::Unseen,
            });
        }
    }
    if reports == 0 {
        return must(
            after["state"] == known["state"],
            "changed without any report",
        );
    }
    must(
        reachable(&changed, reports - 1, another && goes_on(after)),
        "changed by nobody who can have reported since",
    )
}
