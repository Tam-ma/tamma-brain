//! `tamma-brain-flows run`: options, the local gateway, and JSON lines out.

use std::{
    io::{BufRead, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
};

use serde_json::{json, Value};
use tamma_brain_core::{
    catalog::ENGINE_VERSION,
    pack::CompiledPack,
    requires::{RequiresDef, GATEWAY_VERSION},
    semver::Version,
};
use tamma_brain_protocol::IssueContext;

use super::{
    envelope,
    gateway::{wrangler_command, Keys, Seat, Workerd},
    is_abort,
    replay::{compare, Recording},
    run,
    script::{stages_named, Script},
    stage_list, supervisor, Control, Mode, Options, Stop, DEFAULT_MAX_STEPS,
};
use crate::{folder_pack_files, release, requires};

pub const USAGE: &str = "usage:
  tamma-brain-flows run dry-run --definition <pack.json | pack_id@version> [--workflow <id>] [options]
  tamma-brain-flows run sandbox --definition <...> --receipts <file.json> [--workflow <id>] [options]
  tamma-brain-flows run replay  --events <recorded.jsonl> [--definition <...>] [--workflow <id>] [options]
options:
  --engine <N>            run as engine version N
  --break <stage>         pause before this stage (repeatable); control lines on stdin
  --step                  pause before every stage; control lines on stdin
  --control               read control lines on stdin without pausing at first
  --issue <file.json>     the issue to run on ({title, summary, labels, language})
  --max-steps <N>         stop after N steps (default 500)
  --worker <dir>          the built Lite Worker (default crates/tamma-brain-lite-worker/build)
  --wrangler <command>    default: the wrangler bundled beside this program, else npx --yes wrangler@4.169.1
  --node <path>           the Node that starts the bundled wrangler (default: node on the PATH)
  --packs <dir>           where <pack_id@version> is looked up: <dir>/<pack id>/<version>.json
  --root <dir>            this repository, for the built Worker (default .)";

/// The recording and the replay differ.
pub const EXIT_DIFFERENT: u8 = 1;
/// The runner could not do what was asked.
pub const EXIT_ERROR: u8 = 2;
/// Stopped by `abort`, or by closing the control input.
pub const EXIT_ABORTED: u8 = 3;

#[derive(Debug, Default, PartialEq)]
struct Args {
    definition: Option<String>,
    workflow: Option<String>,
    receipts: Option<PathBuf>,
    events: Option<PathBuf>,
    issue: Option<PathBuf>,
    engine: Option<u32>,
    breaks: Vec<String>,
    step: bool,
    control: bool,
    max_steps: Option<u32>,
    worker: Option<PathBuf>,
    wrangler: Option<String>,
    node: Option<PathBuf>,
    packs: Option<PathBuf>,
    root: Option<PathBuf>,
}

fn parse(args: &[String]) -> Option<(Mode, Args)> {
    let mut it = args.iter();
    let mode = Mode::parse(it.next()?)?;
    let mut a = Args::default();
    let mut given = Vec::new();
    while let Some(x) = it.next() {
        // Only breakpoints add up.
        if x != "--break" && given.contains(&x) {
            return None;
        }
        given.push(x);
        match x.as_str() {
            "--step" => a.step = true,
            "--control" => a.control = true,
            flag => {
                let v = it.next()?.clone();
                match flag {
                    "--definition" => a.definition = Some(v),
                    "--workflow" => a.workflow = Some(v),
                    "--receipts" => a.receipts = Some(v.into()),
                    "--events" => a.events = Some(v.into()),
                    "--issue" => a.issue = Some(v.into()),
                    "--engine" => a.engine = Some(v.parse().ok().filter(|n| *n > 0)?),
                    "--break" => a.breaks.extend(stage_list(&v)),
                    "--max-steps" => a.max_steps = Some(v.parse().ok()?),
                    "--worker" => a.worker = Some(v.into()),
                    "--wrangler" => a.wrangler = Some(v),
                    "--node" => a.node = Some(v.into()),
                    "--packs" => a.packs = Some(v.into()),
                    "--root" => a.root = Some(v.into()),
                    _ => return None,
                }
            }
        }
    }
    // A flag that would be ignored is a mistake.
    let ok = a.receipts.is_some() == (mode == Mode::Sandbox)
        && a.events.is_some() == (mode == Mode::Replay)
        && (a.definition.is_some() || mode == Mode::Replay);
    ok.then_some((mode, a))
}

fn usage(m: impl Into<String>) -> Stop {
    Stop::failed("RUNNER.USAGE", m)
}

fn read(p: &Path) -> Result<String, Stop> {
    std::fs::read_to_string(p).map_err(|e| usage(format!("{}: {e}", p.display())))
}

/// A pack file, or a version in the folder `packs` (`pack_id@version`).
/// What it needs is checked before the rest: a pack for a newer engine may
/// hold fields this one cannot read.
fn definition(
    packs: Option<&Path>,
    spec: &str,
    engine: u32,
) -> Result<(String, CompiledPack), Stop> {
    let text = if Path::new(spec).is_file() {
        read(Path::new(spec))?
    } else {
        let dir = packs.ok_or_else(|| {
            usage(format!(
                "{spec}: no such file; for a version, name its folder with --packs"
            ))
        })?;
        let packs = folder_pack_files(dir).map_err(usage)?;
        let found = packs.iter().find(|p| p.tag() == spec);
        let p = found.ok_or_else(|| usage(format!("{spec}: no such file or pack version")))?;
        p.doc.to_string()
    };
    let (min_engine, min_gateway) = needs(&text)?;
    if min_engine > engine || Version::parse(GATEWAY_VERSION).is_some_and(|v| min_gateway > v) {
        return Err(Stop::NeedsGateway {
            tag: spec.into(),
            engine: min_engine,
            gateway: min_gateway.to_string(),
        });
    }
    let pack = CompiledPack::compile(&text, &|_| None)
        .map_err(|e| Stop::failed("RUNNER.INVALID_DEFINITION", e.to_string()))?;
    tamma_brain_lite::packs::check_lite_pack(&pack)
        .map_err(|e| Stop::failed("RUNNER.INVALID_DEFINITION", e.to_string()))?;
    Ok((text, pack))
}

/// The one to run: named, or the pack's only startable one.
fn workflow(pack: &CompiledPack, named: Option<&str>) -> Result<String, Stop> {
    let mut all: Vec<&str> = pack
        .workflows
        .values()
        .filter(|w| !w.child_only)
        .map(|w| w.workflow_id.as_str())
        .collect();
    all.sort_unstable();
    match (named, &all[..]) {
        (Some(w), _) if all.contains(&w) => Ok(w.into()),
        (None, [one]) => Ok(one.to_string()),
        _ => Err(usage(format!(
            "--workflow must be one of: {}",
            all.join(", ")
        ))),
    }
}

/// What the pack needs: the highest of what its playbooks declare and what
/// their content uses. One pack is served or refused as a whole.
fn needs(text: &str) -> Result<(u32, Version), Stop> {
    let doc: Value = serde_json::from_str(text).map_err(|e| usage(e.to_string()))?;
    let releases = release::built_in().map_err(usage)?;
    let mut out = (1, Version::new(0, 0, 0));
    for w in doc["workflows"].as_array().into_iter().flatten() {
        let (e, g) = requires::minimum(w, &releases);
        out = (out.0.max(e), out.1.max(g));
        let declared = serde_json::from_value::<RequiresDef>(w["requires"].clone());
        if let Some((e, g)) = declared.ok().and_then(|r| r.parse()) {
            out = (out.0.max(e), out.1.max(g));
        }
    }
    Ok(out)
}

fn issue(path: Option<&Path>) -> Result<IssueContext, Stop> {
    let text = match path {
        Some(p) => read(p)?,
        None => json!({
            "title": "Login fails with emoji passwords",
            "summary": "Users with emoji passwords get HTTP 500 from POST /login. Expected: login succeeds.",
            "labels": ["bug"],
            "language": "rust"
        })
        .to_string(),
    };
    serde_json::from_str(&text).map_err(|e| usage(format!("issue: {e}")))
}

/// Control lines from stdin; `None` when it is not asked for, so that a
/// caller's stdin is left alone. `stop` is set by an `abort` or the end of
/// stdin as soon as it is read.
fn control(a: &Args, stop: &Arc<AtomicBool>) -> Control {
    let mut c = Control {
        breakpoints: a.breaks.iter().cloned().collect(),
        step: a.step,
        ..Control::default()
    };
    if a.control || a.step || !a.breaks.is_empty() {
        let (tx, rx) = mpsc::channel();
        let stop = stop.clone();
        std::thread::spawn(move || {
            for line in std::io::stdin().lock().lines().map_while(Result::ok) {
                if is_abort(&line) {
                    stop.store(true, Ordering::SeqCst);
                }
                if !line.trim().is_empty() && tx.send(line).is_err() {
                    break;
                }
            }
            stop.store(true, Ordering::SeqCst);
        });
        c.input = Some(rx);
    }
    c
}

fn print(v: &Value) -> Result<(), Stop> {
    let mut out = std::io::stdout().lock();
    writeln!(out, "{v}")
        .and_then(|()| out.flush())
        .map_err(|e| Stop::failed("RUNNER.OUTPUT", e.to_string()))
}

/// Returns the exit code.
pub fn main(args: &[String]) -> u8 {
    if let Some(code) = supervisor::main(args) {
        return code;
    }
    let Some((mode, a)) = parse(args) else {
        eprintln!("{USAGE}");
        let mut v = envelope(None, ENGINE_VERSION);
        v["type"] = "error".into();
        v["code"] = "RUNNER.USAGE".into();
        v["message"] = "the arguments make no sense; see stderr".into();
        let _ = print(&v);
        return EXIT_ERROR;
    };
    let engine = a.engine.unwrap_or(ENGINE_VERSION);
    match go(mode, &a, engine) {
        Ok(0) => 0,
        Ok(_) => EXIT_DIFFERENT,
        Err(Stop::Aborted | Stop::Scripted) => EXIT_ABORTED,
        Err(Stop::NeedsGateway {
            tag,
            engine: needs,
            gateway,
        }) => {
            let mut v = envelope(None, engine);
            v["type"] = "error".into();
            v["code"] = "WORKFLOW.NEEDS_GATEWAY".into();
            v["message"] = format!("{tag} needs engine ≥ {needs} and gateway ≥ {gateway}").into();
            v["needs_engine"] = format!(">={needs}").into();
            v["needs_gateway"] = format!(">={gateway}").into();
            let _ = print(&v);
            EXIT_ERROR
        }
        Err(Stop::Failed { code, message }) => {
            let mut v = envelope(None, engine);
            v["type"] = "error".into();
            v["code"] = code.into();
            v["message"] = message.into();
            let _ = print(&v);
            EXIT_ERROR
        }
    }
}

/// Run it; how many differences a replay found.
fn go(mode: Mode, a: &Args, engine: u32) -> Result<usize, Stop> {
    // From the beginning: the caller can end while the gateway starts.
    let stop = Arc::new(AtomicBool::new(false));
    let control = control(a, &stop);
    let root = a.root.clone().unwrap_or_else(|| ".".into());
    if engine > ENGINE_VERSION {
        return Err(usage(format!("this build has engine {ENGINE_VERSION}")));
    }
    let mut recording = match &a.events {
        Some(p) => Some(Recording::parse(&read(p)?).map_err(usage)?),
        None => None,
    };
    let recorded_tag = recording.as_ref().and_then(|r| r.pack_version.clone());
    let spec = a.definition.clone().or_else(|| recorded_tag.clone());
    let spec = spec.ok_or_else(|| usage("the recording names no version; pass --definition"))?;
    let (text, pack) = definition(a.packs.as_deref(), &spec, engine)?;
    let recorded_flow = recording.as_ref().map(|r| r.runs[0].flow_id.clone());
    let named = a
        .workflow
        .clone()
        .or(recorded_flow.filter(|f| !f.is_empty()));
    let workflow = workflow(&pack, named.as_deref())?;

    for b in &a.breaks {
        if stages_named(&pack, b).is_empty() {
            return Err(usage(format!(
                "--break: no stage {b} in {}",
                pack.version_tag
            )));
        }
    }
    if let Some(rec) = &mut recording {
        rec.name_flow(&workflow);
    }
    let mut unsure = Vec::new();
    let script = match (&a.receipts, &recording) {
        (Some(p), _) => Script::parse(&read(p)?, &pack).map_err(usage)?,
        (None, Some(rec)) => {
            // Read the events with the version they were recorded on, if it is
            // in the folder.
            let own =
                recorded_tag.and_then(|t| definition(a.packs.as_deref(), &t, ENGINE_VERSION).ok());
            let answers = rec.answers(own.as_ref().map_or(&pack, |(_, p)| p));
            unsure = answers.unsure;
            answers.script
        }
        (None, None) => Script::default(),
    };
    let issue = issue(a.issue.as_deref())?;

    let keys = Keys::generate();
    let objects = keys.objects(&pack.version_tag, &text);
    let worker = a
        .worker
        .clone()
        .unwrap_or_else(|| root.join("crates/tamma-brain-lite-worker/build"));
    let wrangler = wrangler_command(a.wrangler.as_deref(), a.node.as_deref()).map_err(usage)?;
    let gateway_failed = |e: String| Stop::failed("RUNNER.GATEWAY", e);
    let vars = keys.vars((engine < ENGINE_VERSION).then_some(engine));
    let gateway = Workerd::start(&worker, &wrangler, &vars, &objects, stop.clone())?;
    let seat = Seat::register(&gateway, &keys.seat);
    if stop.load(Ordering::SeqCst) {
        return Err(Stop::Aborted);
    }
    gateway.started();
    let mut seat = seat.map_err(|e| gateway_failed(format!("{e}\n{}", gateway.log())))?;

    let options = Options {
        mode,
        pack: &pack,
        workflow: &workflow,
        issue,
        script,
        control,
        engine,
        max_steps: a.max_steps.unwrap_or(DEFAULT_MAX_STEPS),
    };
    let done = run(options, &mut |p, b| seat.post(p, b), &mut print)?;
    let Some(rec) = recording else { return Ok(0) };
    report(&rec, &unsure, &done, &pack, &workflow, engine)
}

/// One `replay.difference` line each, then `replay.finished`.
fn report(
    rec: &Recording,
    unsure: &[(String, u32)],
    done: &super::Finished,
    pack: &CompiledPack,
    workflow: &str,
    engine: u32,
) -> Result<usize, Stop> {
    let version = pack.workflows.get(workflow).map(|w| w.version.as_str());
    let line = |kind: &str| {
        let mut v = envelope(version.map(|x| (workflow, x)), engine);
        v["type"] = kind.into();
        v
    };
    let diffs = compare(rec, &done.runs);
    for d in &diffs {
        let mut v = line("replay.difference");
        v["run"] = d.run.into();
        v["only_in"] = d.only_in.into();
        v["seq"] = d.seq.into();
        v["event"] = d.event.clone();
        print(&v)?;
    }
    let last = rec.runs[0].events.last();
    let ended = last.filter(|e| e.kind == "run.finished");
    let mut v = line("replay.finished");
    v["differences"] = diffs.len().into();
    v["recorded"] = json!({
        "pack_version": rec.pack_version,
        "outcome": ended.and_then(|e| e.outcome.clone()),
        "complete": ended.is_some(),
        "receipts": !rec.from_events(),
        "unsure": unsure.iter().map(|(stage, seq)| json!({"stage_id": stage, "seq": seq}))
            .collect::<Vec<_>>(),
    });
    v["replayed"] = json!({"pack_version": pack.version_tag, "outcome": done.outcome});
    print(&v)?;
    Ok(diffs.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &str) -> Option<(Mode, Args)> {
        parse(&s.split(' ').map(String::from).collect::<Vec<_>>())
    }

    #[test]
    fn each_mode_takes_its_own_inputs() {
        assert!(args("dry-run --definition a@1.0.0 --engine 2 --break x,y --step").is_some());
        assert!(args("sandbox --definition a@1.0.0 --receipts r.json").is_some());
        assert!(args("replay --events e.jsonl").is_some());
        for bad in [
            "deploy --definition a",
            "dry-run",
            "dry-run --definition a --receipts r.json",
            "sandbox --definition a",
            "replay --definition a",
            "dry-run --definition a --engine 0",
            "dry-run --definition a --remote x",
            "dry-run --definition",
        ] {
            assert!(args(bad).is_none(), "{bad}");
        }
    }
}
