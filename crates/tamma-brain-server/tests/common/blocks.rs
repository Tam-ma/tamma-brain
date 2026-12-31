//! A stand-in for a cell's side of `blocks.v1`: what the reference server of
//! the form answers, for the flows in `tests/blocks-v1`. Every message is
//! checked, the next state and the whole answer are worked out, then both
//! are kept in one go; the caller holds one lock around all of it.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Map, Value};

type Object = Map<String, Value>;
type Refusal = (u16, &'static str);

/// How long a flow takes no start after its first version of this form.
pub const PAUSE_MS: u64 = 5 * 60 * 1000;

/// One of the shared files.
pub fn shared(name: &str) -> Value {
    let path = format!("{}/tests/blocks-v1/{name}.json", env!("CARGO_MANIFEST_DIR"));
    serde_json::from_str(&std::fs::read_to_string(path).expect("shared file")).expect("json")
}

struct Flow {
    file: Value,
    piece: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Run {
    person: String,
    computer: String,
    flow: String,
    version: String,
    inputs: Object,
    pub number: i64,
    pub block: String,
    pub ended: Option<String>,
    loops: BTreeMap<String, u64>,
    taken: BTreeMap<i64, (String, String, Object)>,
    state: Object,
}

/// The flows and runs of one database.
pub struct Store {
    pub piece: u32,
    flows: BTreeMap<(String, String), Flow>,
    pub withdrawn: BTreeSet<(String, String)>,
    /// When a flow got its first version of this form. One that isn't here
    /// has had it for long.
    first: BTreeMap<String, u64>,
    pub now_ms: u64,
    pub runs: BTreeMap<String, Run>,
    /// Runs whose record isn't the one that was saved. Whose they are is known.
    pub damaged: BTreeSet<String>,
    /// Damaged runs that were ended: their end stands apart. They stay
    /// damaged and over, also if the record is put right.
    apart: BTreeSet<String>,
    /// Versions whose stored files are damaged.
    pub spoiled: BTreeSet<(String, String)>,
    /// Runs that also name somebody else.
    pub two_people: BTreeMap<String, String>,
    /// Run ids that something stored names, and nobody can tell whose.
    pub nobodys: BTreeSet<String>,
    pub fits: usize,
}

fn id_ok(s: &str) -> bool {
    s.len() == 36
        && s.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_digit() || (b'a'..=b'f').contains(&b),
        })
}

/// Every text under one of `keys`, at any depth.
fn named(v: &Value, keys: &[&str], out: &mut BTreeSet<String>) {
    match v {
        Value::Array(items) => items.iter().for_each(|x| named(x, keys, out)),
        Value::Object(m) => {
            for (k, x) in m {
                if let (true, Some(s)) = (keys.contains(&k.as_str()), x.as_str()) {
                    out.insert(s.to_string());
                }
                named(x, keys, out);
            }
        }
        _ => {}
    }
}

/// Every way inside a way, and itself.
fn ways<'a>(way: &'a Value, out: &mut Vec<&'a Value>) {
    out.push(way);
    for k in ["then", "else"] {
        if let Some(w) = way.get(k) {
            ways(w, out);
        }
    }
}

impl Flow {
    fn block(&self, id: &str) -> &Value {
        self.stages()
            .iter()
            .find(|b| b["stage_id"] == id)
            .expect("a block of the flow")
    }

    fn stages(&self) -> &Vec<Value> {
        self.file["stages"].as_array().expect("stages")
    }

    fn limit(&self, counter: &str) -> u64 {
        let setting = self.file["loops"][counter]["max"]["setting"]
            .as_str()
            .expect("setting");
        self.file["settings"][setting]["default"]
            .as_u64()
            .expect("number")
    }

    /// What goes out with a block.
    fn handed(&self, block: &Value) -> Object {
        let empty = Object::new();
        let all = self.file["parts"].as_object().unwrap_or(&empty);
        let mut app_parts = Object::new();
        for k in ["on_message", "on_failed"] {
            if let Some(p) = self.file[k].as_str().filter(|p| all.contains_key(*p)) {
                app_parts.insert(k.into(), json!(p));
            }
        }
        let mut need: BTreeSet<String> = app_parts
            .values()
            .filter_map(|p| p.as_str().map(str::to_string))
            .collect();
        named(&block["inside"], &["part", "on_failed"], &mut need);
        loop {
            let mut more = need.clone();
            for p in &need {
                if let Some(part) = all.get(p) {
                    named(part, &["part", "on_failed"], &mut more);
                }
            }
            if more == need {
                break;
            }
            need = more;
        }
        let only = |from: &Value, names: &BTreeSet<String>| -> Object {
            from.as_object()
                .into_iter()
                .flatten()
                .filter(|(k, _)| names.contains(*k))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect()
        };
        let parts = only(&self.file["parts"], &need);
        let used = |key: &str| {
            let mut names = BTreeSet::new();
            named(&block["inside"], &[key], &mut names);
            parts.values().for_each(|p| named(p, &[key], &mut names));
            names
        };
        let done: Vec<&Value> = block["options"]
            .as_array()
            .expect("options")
            .iter()
            .filter(|o| {
                let mut all = Vec::new();
                ways(&block["routes"][o.as_str().expect("word")], &mut all);
                all.iter()
                    .any(|w| w.get("end").is_some_and(|e| e != "stopped"))
            })
            .collect();
        let answer = json!({
            "form_version": self.file["form_version"],
            "piece": self.piece,
            "definition": block,
            "app_parts": app_parts,
            "ends_as_done": done,
            "settings": only(&self.file["settings"], &used("setting")),
            "texts": only(&self.file["texts"], &used("question")),
            "parts": parts,
        });
        answer.as_object().expect("object").clone()
    }
}

/// The check of `state` and `inputs`.
fn why_refused(declared: &Value, sent: &Object) -> Option<&'static str> {
    let empty = Object::new();
    let declared = declared.as_object().unwrap_or(&empty);
    if sent.keys().any(|k| !declared.contains_key(k)) {
        return Some("unknown_field");
    }
    let fits = |d: &Value, v: &Value| match d["type"].as_str().expect("type") {
        "bool" => v.is_boolean(),
        "number" => v.as_i64().is_some_and(|n| {
            d["min"].as_i64().expect("min") <= n && n <= d["max"].as_i64().expect("max")
        }),
        "word" => d["values"].as_array().expect("values").contains(v),
        _ => v.is_null() || v.as_str().is_some_and(id_ok),
    };
    let right = declared
        .iter()
        .all(|(k, d)| sent.get(k).is_some_and(|v| fits(d, v)));
    (!right).then_some("invalid_state")
}

fn newest_first(v: &str) -> Vec<u64> {
    v.split('.').map(|n| n.parse().expect("number")).collect()
}

impl Store {
    /// The flows the shared cases name. The piece each needs is the one the
    /// form's own tool gives.
    pub fn new(piece: u32) -> Self {
        let mut s = Self {
            piece,
            flows: BTreeMap::new(),
            withdrawn: BTreeSet::new(),
            first: BTreeMap::new(),
            now_ms: 0,
            runs: BTreeMap::new(),
            damaged: BTreeSet::new(),
            spoiled: BTreeSet::new(),
            apart: BTreeSet::new(),
            two_people: BTreeMap::new(),
            nobodys: BTreeSet::new(),
            fits: 50,
        };
        s.publish("sample-flow", "2.0.0", "flow-state", 2);
        s.publish("other-flow", "2.0.0", "flow-step-failed", 1);
        s.publish("outer-limit", "1.0.0", "flow-outer-limit", 1);
        s.publish("read-project", "1.0.0", "flow-read-project", 3);
        s
    }

    pub fn publish(&mut self, flow: &str, version: &str, file: &str, piece: u32) {
        self.publish_file(flow, version, shared(file), piece);
    }

    pub fn publish_file(&mut self, flow: &str, version: &str, file: Value, piece: u32) {
        self.flows
            .insert((flow.into(), version.into()), Flow { file, piece });
    }

    /// The first version of a flow in this form, published at `now_ms`.
    pub fn publish_first(&mut self, flow: &str, file: Value, piece: u32, now_ms: u64) {
        self.publish_file(flow, "1.0.0", file, piece);
        self.first.insert(flow.into(), now_ms);
    }

    /// Whether a new run of this flow has to wait.
    fn pauses(&self, flow: &str) -> bool {
        let first = self.first.get(flow);
        first.is_some_and(|at| self.now_ms < at + PAUSE_MS)
    }

    /// An older thing in the store.
    pub fn older_form(&mut self, flow: &str, version: &str) {
        let f = self
            .flows
            .get_mut(&(flow.into(), version.into()))
            .expect("flow");
        f.file["form_version"] = json!("3.9.2");
    }

    fn fit(&self, f: &Flow) -> Result<(), Refusal> {
        if f.file["form_version"] != "4.0" {
            return Err((409, "other_form_version"));
        }
        if f.piece > self.piece {
            return Err((409, "not_built_yet"));
        }
        Ok(())
    }

    fn at(&self, id: &str, r: &Run) -> Result<Value, Refusal> {
        let f = &self.flows[&(r.flow.clone(), r.version.clone())];
        let mut out = json!({
            "run_id": id, "flow": r.flow, "version": r.version,
            "number": r.number, "state": r.state,
        });
        let o = out.as_object_mut().expect("object");
        if let Some(e) = &r.ended {
            o.insert("ended".into(), json!(e));
            return Ok(out);
        }
        self.fit(f)?;
        let block = f.block(&r.block);
        o.insert("block".into(), json!(r.block));
        o.extend(f.handed(block));
        let mut at_limit = BTreeSet::new();
        for way in block["routes"].as_object().expect("routes").values() {
            let mut all = Vec::new();
            ways(way, &mut all);
            for l in all
                .iter()
                .filter_map(|w| w.get("loop").and_then(Value::as_str))
            {
                if r.loops.get(l).copied().unwrap_or(0) >= f.limit(l) {
                    at_limit.insert(l.to_string());
                }
            }
        }
        o.insert("at_limit".into(), json!(at_limit));
        Ok(out)
    }

    fn mine(&self, who: &str, id: &str) -> Result<Run, Refusal> {
        match self.runs.get(id) {
            Some(r) if r.person == who && !self.two_people.contains_key(id) => Ok(r.clone()),
            _ => Err((404, "unknown_run")),
        }
    }

    /// The one door for a new run: `None` if nothing stored names the id.
    fn known(&self, who: &str, id: &str) -> Result<Option<Run>, Refusal> {
        if self.nobodys.contains(id) {
            return Err((500, ""));
        }
        match self.runs.contains_key(id) {
            true => self.whole(who, id).map(Some),
            false => Ok(None),
        }
    }

    /// The same, for what needs the whole record.
    fn whole(&self, who: &str, id: &str) -> Result<Run, Refusal> {
        let r = self.mine(who, id)?;
        match self.is_whole(id, &r) {
            true => Ok(r),
            false => Err((500, "")),
        }
    }

    /// The run and its version are as they were saved, and no end stands
    /// apart.
    fn is_whole(&self, id: &str, r: &Run) -> bool {
        let version = (r.flow.clone(), r.version.clone());
        !self.damaged.contains(id) && !self.apart.contains(id) && !self.spoiled.contains(&version)
    }

    /// How the run ended, if that can be shown. `cancelled` is the server's
    /// own word: it counts if it stands apart, or in a record that is as it
    /// was saved, whatever else is damaged. It makes nothing whole.
    fn over(&self, id: &str, r: &Run) -> Option<String> {
        if self.apart.contains(id) {
            return Some("cancelled".into());
        }
        let end = r.ended.clone().filter(|_| !self.damaged.contains(id))?;
        (self.is_whole(id, r) || end == "cancelled").then_some(end)
    }

    /// The check of a message's values against the fields. An id has to be a
    /// run of this person that is whole.
    fn values(&self, who: &str, declared: &Value, sent: &Object) -> Result<(), Refusal> {
        if let Some(code) = why_refused(declared, sent) {
            return Err((400, code));
        }
        let mut ids = sent.iter().filter(|(k, _)| declared[*k]["type"] == "id");
        match ids.any(|(_, v)| v.as_str().is_some_and(|id| self.whole(who, id).is_err())) {
            true => Err((400, "invalid_state")),
            false => Ok(()),
        }
    }

    /// The whole answer is there before anything is kept.
    fn save(&mut self, id: &str, r: Run) -> Result<Value, Refusal> {
        let answer = self.at(id, &r)?;
        self.runs.insert(id.into(), r);
        Ok(answer)
    }

    fn start(&mut self, who: &str, m: &Value) -> Result<Value, Refusal> {
        let id = m["run_id"].as_str().expect("id");
        let inputs = m["inputs"].as_object().expect("inputs");
        let known = self.known(who, id)?;
        if known.as_ref().is_some_and(|r| m["computer"] != r.computer) {
            return Err((409, "other_computer"));
        }
        if m["paid"] != true {
            return Err((403, "ENTITLEMENT.TAMMA_AI_REQUIRED"));
        }
        if let Some(r) = known {
            if m["flow"] != r.flow || &r.inputs != inputs {
                return Err((409, "run_id_taken"));
            }
            return self.at(id, &r);
        }
        if m["may_begin"] != true {
            return Err((404, "unknown_run"));
        }
        let flow = m["flow"].as_str().expect("flow");
        let there: Vec<_> = self.flows.keys().filter(|(n, _)| n == flow).collect();
        if there.is_empty() {
            return Err((404, "no_block_version"));
        }
        if self.pauses(flow) {
            return Err((503, "instance_unavailable"));
        }
        // Whichever version it is, also a withdrawn one.
        if there.iter().any(|k| self.spoiled.contains(*k)) {
            return Err((500, ""));
        }
        let key = there
            .into_iter()
            .filter(|k| !self.withdrawn.contains(*k))
            .max_by_key(|(_, v)| newest_first(v))
            .ok_or((409, "withdrawn"))?
            .clone();
        let f = &self.flows[&key];
        self.fit(f)?;
        if f.stages().len() == 1 {
            return Err((409, "other_way"));
        }
        self.values(who, &f.file["inputs"], inputs)?;
        let mut state = Object::new();
        for b in f.stages() {
            for (n, d) in b["state"].as_object().expect("state") {
                state.insert(n.clone(), d["default"].clone());
            }
        }
        let run = Run {
            person: who.into(),
            computer: m["computer"].as_str().expect("computer").into(),
            block: f.stages()[0]["stage_id"].as_str().expect("name").into(),
            flow: key.0,
            version: key.1,
            inputs: inputs.clone(),
            number: 1,
            ended: None,
            loops: BTreeMap::new(),
            taken: BTreeMap::new(),
            state,
        };
        self.save(id, run)
    }

    fn report(&mut self, who: &str, m: &Value) -> Result<Value, Refusal> {
        let id = m["run_id"].as_str().expect("id");
        let mut r = self.known(who, id)?.ok_or((404, "unknown_run"))?;
        if m["computer"] != r.computer {
            return Err((409, "other_computer"));
        }
        if m["paid"] != true {
            return Err((403, "ENTITLEMENT.TAMMA_AI_REQUIRED"));
        }
        let number = m["number"].as_i64().expect("number");
        let result = m["result"].as_str().expect("result");
        let sent = m["state"].as_object().expect("state");
        if m["flow"] != r.flow || m["version"] != r.version {
            return Err((409, "not_this_step"));
        }
        if let Some((block, was, state)) = r.taken.get(&number) {
            if m["block"] != *block {
                return Err((409, "not_this_step"));
            }
            if was != result || state != sent {
                return Err((409, "already_answered"));
            }
            return self.at(id, &r);
        }
        if number != r.number || m["block"] != r.block {
            return Err((409, "not_this_step"));
        }
        if r.ended.is_some() {
            return self.at(id, &r);
        }
        let f = &self.flows[&(r.flow.clone(), r.version.clone())];
        self.fit(f)?;
        let block = f.block(&r.block);
        if !block["options"]
            .as_array()
            .expect("options")
            .iter()
            .any(|o| o == result)
        {
            return Err((400, "invalid_result"));
        }
        let none = json!({});
        let declared = if result == "stopped" {
            &none
        } else {
            &block["state"]
        };
        self.values(who, declared, sent)?;
        r.taken
            .insert(number, (r.block.clone(), result.into(), sent.clone()));
        r.state.extend(sent.clone());
        let mut way = &block["routes"][result];
        let to = loop {
            if way == "next" {
                let at = f.stages().iter().position(|b| b["stage_id"] == r.block);
                break Some(f.stages()[at.expect("place") + 1]["stage_id"].clone());
            }
            if let Some(test) = way.get("if") {
                let name = test["field"].as_str().expect("field");
                let v = r.state.get(name).or(r.inputs.get(name)).expect("value");
                let yes = match test.get("is") {
                    Some(is) => is == v,
                    None => v.as_i64() >= test["at_least"].as_i64(),
                };
                way = &way[if yes { "then" } else { "else" }];
                continue;
            }
            if let Some(l) = way.get("loop").and_then(Value::as_str) {
                let used = r.loops.entry(l.into()).or_default();
                if *used >= f.limit(l) {
                    way = &way["else"];
                    continue;
                }
                *used += 1;
            }
            for l in way["reset"].as_array().into_iter().flatten() {
                r.loops.insert(l.as_str().expect("counter").into(), 0);
            }
            break way.get("goto").cloned();
        };
        match to {
            Some(b) => {
                r.block = b.as_str().expect("name").into();
                r.number += 1;
            }
            None => r.ended = way["end"].as_str().map(str::to_string),
        }
        self.save(id, r)
    }

    /// One message as the gateway sends it, after its signature was checked.
    pub fn message(&mut self, what: &str, who: &str, m: &Value) -> (u16, Value) {
        if what == "start" && !m["may_begin"].is_boolean() {
            return (400, json!({"error": "invalid_body"}));
        }
        let id = m["run_id"].as_str().unwrap_or_default().to_string();
        let answer = match what {
            "start" => self.start(who, m),
            "report" => self.report(who, m),
            "where" => self.whole(who, &id).and_then(|r| self.at(&id, &r)),
            _ => self.mine(who, &id).map(|mut r| {
                let ended = self.over(&id, &r).unwrap_or_else(|| {
                    if self.damaged.contains(&id) {
                        self.apart.insert(id.clone());
                    } else {
                        r.ended = Some("cancelled".into());
                        self.runs.insert(id.clone(), r);
                    }
                    "cancelled".into()
                });
                json!({ "run_id": id, "ended": ended })
            }),
        };
        match answer {
            Ok(a) => (200, a),
            // A plain refusal, without a code.
            Err((500, _)) => (500, json!({})),
            Err((status, code)) => (status, json!({ "error": code })),
        }
    }

    /// The new fields of `/workflows/active`; `None`: the answer fails.
    pub fn open_runs(&self, who: &str, computer: &Value) -> Option<(Value, bool)> {
        let named = |(id, other): (&String, &String)| other == who || self.runs[id].person == who;
        if self.two_people.iter().any(named) {
            return None;
        }
        let mine: Vec<Value> = self
            .runs
            .iter()
            .filter(|(id, r)| r.person == who && self.over(id, r).is_none())
            .map(|(id, r)| match self.is_whole(id, r) {
                false => json!({ "run_id": id }),
                true => json!({"run_id": id, "flow": r.flow, "version": r.version,
                               "block": r.block, "on_this_computer": computer == &r.computer}),
            })
            .collect();
        let more = mine.len() > self.fits;
        Some((mine.into_iter().take(self.fits).collect::<Value>(), more))
    }

    /// The new fields of `/workflows/catalog`: every version that is whole
    /// and not withdrawn. Only the one a start takes is available; if any
    /// version of the flow is damaged, none is.
    pub fn listed(&self) -> (Value, Value) {
        let mut newest: BTreeMap<&str, &str> = BTreeMap::new();
        let offered = |key: &(String, String)| !self.withdrawn.contains(key);
        for (flow, version) in self.flows.keys().filter(|k| offered(k)) {
            let best = newest.entry(flow).or_insert(version);
            if newest_first(best) < newest_first(version) {
                *best = version;
            }
        }
        let flows = self
            .flows
            .iter()
            .filter(|(key, _)| offered(key) && !self.spoiled.contains(*key))
            .map(|((flow, version), f)| {
                json!({"flow": flow, "version": version, "piece": f.piece,
                       "form_version": f.file["form_version"], "title": format!("Made up: {flow}"),
                       "delivers_changes": false, "roles": [],
                       "available": newest[flow.as_str()] == version && !self.pauses(flow)
                                    && !self.spoiled.iter().any(|(f, _)| f == flow)})
            })
            .collect();
        let withdrawn = self
            .withdrawn
            .iter()
            .map(|(flow, version)| json!({"flow": flow, "version": version}))
            .collect();
        (flows, withdrawn)
    }
}

// ---- Flows as big as they can be --------------------------------------------

/// The result every block has.
pub const ENDS: &str = "stopped";

fn made_up_step(id: &str, more: Value) -> Value {
    let mut step = json!({"stage_id": id, "kind": "look", "options": ["done"],
                          "routes": {"done": {"end": "done"}}});
    for (k, v) in more.as_object().expect("object") {
        step[k] = v.clone();
    }
    step
}

/// A flow the form's checker accepts: `begin` sets `fields` values, so many
/// of them from inputs, and `use` reads them. `text` is a brief. With the
/// folder `BLOCKS_BIG` set, it is written there for the checker.
pub fn big_flow(
    (fields, inputs): (usize, usize),
    (of_fields, of_inputs): (usize, usize),
    text: &str,
) -> Value {
    // So many characters more, shared out over all of the names.
    let more = |k: usize, all: usize, of: usize| "x".repeat(all / of + usize::from(k < all % of));
    let field = |k: usize| format!("f{k}{}", more(k, of_fields, fields));
    let (mut declared, mut taken, mut set) = (json!({}), json!({}), json!({}));
    for k in 0..fields {
        let f = field(k);
        declared[&f] =
            json!({"type": "bool", "default": false, "used_by": ["use"], "why": "made up"});
        set[&f] = json!(true);
        if k < inputs {
            let i = format!("i{k}{}", more(k, of_inputs, inputs));
            taken[&i] = json!({"type": "bool", "used_by": ["begin"], "why": "made up"});
            set[&f] = json!({ "input": i });
        }
    }
    let mut routes = json!({"done": {"end": "done"}});
    let mut reads = json!({});
    if fields > 0 {
        routes["done"]["set"] = set;
        reads["reads_state"] = (0..fields).map(field).collect();
    }
    let outer = |id: &str, on: Value, state: Value, step: Value| {
        json!({"stage_id": id, "options": ["done", ENDS],
               "routes": {"done": on, ENDS: {"end": ENDS}},
               "state": state, "inside": {"stages": [step]}})
    };
    let mut begin = json!({ "routes": routes });
    if !text.is_empty() {
        begin["brief"] = json!(text);
    }
    let flow = json!({
        "form": "blocks.v1", "form_version": "4.0", "workflow_id": "big-flow",
        "outcomes": ["completed", ENDS], "says_done": ["completed"], "on_message": "beside",
        "settings": {}, "inputs": taken,
        "stages": [
            outer("begin", json!("next"), declared, made_up_step("read", begin)),
            outer("use", json!({"end": "completed"}), json!({}), made_up_step("look", reads)),
        ],
    });
    if let Ok(dir) = std::env::var("BLOCKS_BIG") {
        let name = format!("{dir}/{fields}-{inputs}-{of_fields}-{}.json", text.len());
        std::fs::write(name, flow.to_string()).expect("write");
    }
    flow
}

/// The same JSON with each letter and digit of its texts written as `\u00XX`.
pub fn escaped(v: &Value) -> String {
    let (mut out, mut inside) = (String::new(), false);
    for c in v.to_string().chars() {
        assert!(c != '\\', "nothing is escaped yet");
        match c {
            '"' => inside = !inside,
            c if inside => {
                out += &format!("\\u{:04x}", u32::from(c));
                continue;
            }
            _ => {}
        }
        out.push(c);
    }
    out
}
