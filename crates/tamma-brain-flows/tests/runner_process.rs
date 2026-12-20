//! What the runner starts: only local wrangler commands, without account
//! credentials, and nothing left behind however the runner ends.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
use tamma_brain_core::sample;

/// Records how it was called, and hangs at the command that holds `stop`, with
/// a process of its own, as workerd is to wrangler. At `serve:<path>` it serves,
/// but never answers a request for that path.
const FAKE: &str = r#"
const fs = require("fs");
const [out, stop, ...args] = process.argv.slice(2);
const note = (name, text) => fs.appendFileSync(`${out}/${name}`, text);
const call = args.join(" ");
note("args", call + "\n");
note("env", Object.keys(process.env).join("\n") + "\n");
const look = (dir) => {
  for (const e of fs.readdirSync(dir)) {
    const f = `${dir}/${e}`, s = fs.statSync(f);
    if (process.platform !== "win32" && s.mode & 0o066) note("open", f + "\n");
    if (s.isDirectory()) look(f);
  }
};
look(".");
fs.writeFileSync(`${out}/cwd`, process.cwd());
fs.writeFileSync(`${out}/tmp`, require("os").tmpdir());
fs.copyFileSync(".dev.vars", `${out}/secrets`);
fs.writeFileSync(`${process.env.TMPDIR}/left`, "");
const hang = () => {
  const c = require("child_process").spawn(process.execPath, ["-e", "setInterval(() => {}, 1000)"], { stdio: "ignore" });
  c.on("spawn", () => {
    fs.writeFileSync(`${out}/pids.new`, `${process.pid} ${c.pid}`);
    fs.renameSync(`${out}/pids.new`, `${out}/pids`);
  });
  setInterval(() => {}, 1000);
};
if (call.includes(stop)) hang();
else if (args[0] === "dev" && stop.startsWith("serve:")) {
  const server = require("http").createServer((q, r) => (q.url === stop.slice(6) ? hang() : r.end("{}")));
  server.listen(0, "127.0.0.1", () => console.log(`Ready on http://127.0.0.1:${server.address().port}`));
} else if (args[0] === "dev") {
  const vars = fs.readFileSync(".dev.vars", "utf8");
  console.log(vars + vars.split("\n").map((l) => l.slice(0, 40)).join("\n"));
  console.error("it broke");
  process.exitCode = 1;
}
"#;

/// A directory whose name has a space, as many on Windows do.
fn place() -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().expect("dir");
    let out = tmp.path().join("a place");
    fs::create_dir(&out).expect("dir");
    (tmp, out)
}

/// The runner on the fake wrangler, which hangs at `stop`.
fn runner(out: &Path, stop: &str) -> Command {
    fs::write(out.join("fake.js"), FAKE).expect("write");
    fs::write(out.join("index.js"), "").expect("write");
    let about = format!(r#"{{"version": "{}"}}"#, env!("CARGO_PKG_VERSION"));
    fs::write(out.join("package.json"), about).expect("write");
    let bin = env!("CARGO_BIN_EXE_tamma-brain-flows");
    let mut c = if cfg!(unix) {
        let mut c = Command::new("sh");
        c.args(["-c", r#"umask 000; exec "$@""#, "sh", bin]);
        c
    } else {
        Command::new(bin)
    };
    c.args(["run", "dry-run", "--definition", "sample@1.1.1"])
        .args(["--workflow", "sample-main"])
        .args(["--packs", "../tamma-brain-core/tests/sample-packs"])
        .arg("--worker")
        .arg(out)
        .arg("--wrangler")
        .arg(format!(r#"node "{0}/fake.js" "{0}" {stop}"#, out.display()))
        .env("CLOUDFLARE_API_TOKEN", "secret")
        .env("WRANGLER_CF_AUTHORIZATION_TOKEN", "secret")
        .env("CF_API_TOKEN", "secret");
    c
}

fn until(what: &str, done: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(Instant::now() < end, "{what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn read(dir: &Path, name: &str) -> String {
    fs::read_to_string(dir.join(name)).unwrap_or_default()
}

/// Every wrangler command so far was local, saw no account, and left its ports
/// to the system: runs side by side would race for any other.
fn check_calls(out: &Path, count: usize) {
    let args = read(out, "args");
    let lines: Vec<&str> = args.lines().collect();
    assert_eq!(lines.len(), count, "{args}");
    for l in &lines {
        assert!(
            l.starts_with("r2 object put ")
                || l.starts_with("dev --ip 127.0.0.1 --port 0 --inspector-port 0 "),
            "{l}"
        );
        assert!(l.contains(" --local") && !l.contains("--remote"), "{l}");
    }
    let env = read(out, "env");
    for name in env.lines() {
        // The one Cloudflare setting it gets: no fetch of `request.cf`.
        let off = name == "CLOUDFLARE_CF_FETCH_ENABLED";
        let account = !off && (name.starts_with("CF_") || name.starts_with("CLOUDFLARE"));
        assert!(!account && !name.contains("TOKEN"), "{env}");
    }
    // Nothing anyone else could read, whatever the umask.
    assert_eq!(read(out, "open"), "");
}

/// Wait until the fake wrangler hangs at `stop`.
fn start(c: &mut Command, out: &Path) -> Child {
    let child = c.stdout(Stdio::null()).spawn().expect("runner");
    until("wrangler did not start", || out.join("pids").exists());
    child
}

/// Neither wrangler, nor what it started, nor the run's directory is left.
fn check_gone(out: &Path) {
    let pids = read(out, "pids");
    assert_eq!(pids.split(' ').count(), 2, "{pids}");
    for pid in pids.split(' ') {
        until("a process outlived the runner", || {
            let alive = Command::new("node")
                .args(["-e", "process.kill(+process.argv[1], 0)", pid])
                .stderr(Stdio::null())
                .status();
            !alive.expect("node").success()
        });
    }
    let dir = read(out, "cwd");
    // Where wrangler keeps its own temporary files is inside it.
    assert!(read(out, "tmp").starts_with(&dir));
    until("the run's directory was left", || !Path::new(&dir).exists());
}

#[test]
fn killing_the_runner_at_any_point_leaves_nothing_behind() {
    for (i, stop) in ["flows/", "index.json", "dev"].iter().enumerate() {
        let (_tmp, out) = place();
        let mut runner = start(&mut runner(&out, stop), &out);
        runner.kill().expect("kill");
        runner.wait().expect("wait");
        check_calls(&out, i + 1);
        check_gone(&out);
    }
}

/// The gateway can take a minute to start. A caller that ends then, or says
/// `abort`, does not wait for it.
#[test]
fn the_control_input_counts_while_the_gateway_starts() {
    let register = "serve:/v1/devices/register";
    for (abort, stop) in [
        (false, "dev"),
        (true, "dev"),
        (true, "serve:/healthz"),
        (true, "serve:/v1/lite/flows"),
        (false, register),
        (true, register),
    ] {
        let (_tmp, out) = place();
        let mut c = runner(&out, stop);
        let mut runner = start(c.arg("--control").stdin(Stdio::piped()), &out);
        let mut input = runner.stdin.take();
        if abort {
            let i = input.as_mut().expect("stdin");
            i.write_all(b"resume\nabort\n").expect("write");
        } else {
            input = None;
        }
        let end = Instant::now() + Duration::from_secs(10);
        let code = loop {
            if let Some(s) = runner.try_wait().expect("wait") {
                break s.code();
            }
            assert!(Instant::now() < end, "it waited for the gateway: {stop}");
            std::thread::sleep(Duration::from_millis(50));
        };
        drop(input);
        assert_eq!(code, Some(3));
        check_gone(&out);
    }
}

/// The supervisor deletes only the directory it made itself.
#[test]
fn the_supervisor_takes_no_directory() {
    let (_tmp, out) = place();
    let mut c = Command::new(env!("CARGO_BIN_EXE_tamma-brain-flows"));
    c.args(["run", "local-supervisor"]).arg(&out);
    let said = c.stdin(Stdio::null()).output().expect("run");
    let dir = String::from_utf8(said.stdout).expect("text");
    assert!(said.status.success() && dir.contains("tamma-flow-runner-"));
    assert!(out.exists() && !Path::new(dir.trim_end()).exists());
}

#[test]
fn a_gateway_that_fails_says_why_without_its_secrets() {
    let (_tmp, out) = place();
    let out = out.as_path();
    let r = runner(out, "nothing").output().expect("run");
    assert_eq!(r.status.code(), Some(2));
    let text = String::from_utf8([r.stdout, r.stderr].concat()).expect("text");
    assert!(
        text.contains("RUNNER.GATEWAY") && text.contains("it broke"),
        "{text}"
    );
    check_calls(out, 3);
    let secrets = read(out, "secrets");
    assert_eq!(secrets.lines().count(), 3);
    for l in secrets.lines() {
        let (name, value) = l.split_once('=').expect("secret");
        let value = value
            .trim_matches('"')
            .rsplit(':')
            .next()
            .unwrap_or_default();
        assert!(value.len() > 40);
        assert!(text.contains(name) && !text.contains(&value[..8]), "{name}");
    }
    assert!(!Path::new(read(out, "cwd").trim()).exists());
}

#[test]
fn what_cannot_run_is_one_error_line_and_exit_code_2() {
    let run = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_tamma-brain-flows"))
            .args(["run", "dry-run"])
            .args(["--packs", "../tamma-brain-core/tests/sample-packs"])
            .args(args)
            .output()
            .expect("run");
        assert_eq!(out.status.code(), Some(2));
        String::from_utf8(out.stdout).expect("text")
    };
    let pack = ["--definition", "sample@1.1.1"];
    let flow = ["--workflow", "sample-main"];
    // 1.1.1 has a changelog, which came with engine 2.
    for (extra, says) in [
        (vec!["--engine", "1"], r#""needs_engine":">=2""#),
        (vec!["--engine", "99"], "this build has engine"),
        (vec!["--break", "nope"], "no stage nope"),
        (vec!["--worker", "/nonexistent"], "worker-build --release"),
    ] {
        let text = run(&[&pack[..], &flow[..], &extra[..]].concat());
        assert_eq!(text.lines().count(), 1, "{text}");
        let v: serde_json::Value = serde_json::from_str(&text).expect("json");
        assert_eq!(v["type"], "error");
        assert!(text.contains(says), "{text}");
    }
    let text = run(&pack);
    assert!(text.contains("sample-main, sample-quick"), "{text}");
    let text = run(&["--definition", "sample@9.9.9"]);
    assert!(text.contains("no such file or pack version"), "{text}");
    // Arguments that make no sense are an error line too.
    let text = run(&["--definition", "sample@1.1.1", "--engine", "0"]);
    assert!(text.contains("RUNNER.USAGE"), "{text}");

    // A pack from the future is too new, not invalid, even with fields this
    // build cannot read.
    let tmp = tempfile::tempdir().expect("dir");
    let file = tmp.path().join("pack.json");
    let pack = sample::LATEST;
    let mut v: serde_json::Value = serde_json::from_str(pack).expect("json");
    v["workflows"][0]["requires"] = serde_json::json!({"engine": ">=40", "gateway": ">=9.0.0"});
    v["workflows"][0]["from_the_future"] = true.into();
    fs::write(&file, v.to_string()).expect("write");
    let file = file.display().to_string();
    let text = run(&["--definition", &file, "--workflow", "sample-main"]);
    let v: serde_json::Value = serde_json::from_str(&text).expect("json");
    assert_eq!(v["code"], "WORKFLOW.NEEDS_GATEWAY");
    assert_eq!(v["needs_engine"], ">=40");
    assert_eq!(v["needs_gateway"], ">=9.0.0");
}
