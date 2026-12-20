//! What the runner starts: only local wrangler commands, without account
//! credentials, and nothing left behind when the runner is killed.
#![cfg(unix)]

use std::{
    fs,
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};
use tamma_brain_core::sample;

/// Records how it was called, and hangs at the command that holds `$2`.
const FAKE: &str = r#"out=$1 stop=$2; shift 2
echo "$@" >> "$out/args"
env | cut -d= -f1 >> "$out/env"
find . -perm -040 -o -perm -004 -o -perm -020 -o -perm -002 >> "$out/open"
pwd > "$out/cwd"
cp .dev.vars "$out/secrets"
case "$*" in *"$stop"*) echo $$ > "$out/pid.new"; mv "$out/pid.new" "$out/pid"; exec sleep 300;; esac
if [ "$1" = dev ]; then cat .dev.vars; cut -c1-40 .dev.vars; echo "it broke" >&2; exit 1; fi
"#;

/// The runner on the fake wrangler, which hangs at `stop`.
fn runner(out: &Path, stop: &str) -> Command {
    fs::write(out.join("fake.sh"), FAKE).expect("write");
    fs::write(out.join("index.js"), "").expect("write");
    let about = format!(r#"{{"version": "{}"}}"#, env!("CARGO_PKG_VERSION"));
    fs::write(out.join("package.json"), about).expect("write");
    let mut c = Command::new("sh");
    c.args(["-c", r#"umask 000; exec "$@""#, "sh"])
        .arg(env!("CARGO_BIN_EXE_tamma-brain-flows"))
        .args(["run", "dry-run", "--definition", "sample@1.1.1"])
        .args(["--workflow", "sample-main"])
        .args(["--packs", "../tamma-brain-core/tests/sample-packs"])
        .arg("--worker")
        .arg(out)
        .arg("--wrangler")
        .arg(format!("sh {0}/fake.sh {0} {stop}", out.display()))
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
    for name in ["CLOUDFLARE", "CF_", "TOKEN"] {
        assert!(!env.contains(name), "{env}");
    }
    // Nothing anyone else could read, whatever the umask.
    assert_eq!(read(out, "open"), "");
}

#[test]
fn killing_the_runner_at_any_point_leaves_nothing_behind() {
    for (i, stop) in ["flows/", "index.json", "dev"].iter().enumerate() {
        let tmp = tempfile::tempdir().expect("dir");
        let out = tmp.path();
        let mut runner = runner(out, stop)
            .stdout(Stdio::null())
            .spawn()
            .expect("runner");
        until("wrangler did not start", || out.join("pid").exists());
        runner.kill().expect("kill");
        runner.wait().expect("wait");
        check_calls(out, i + 1);

        let pid = read(out, "pid");
        until("wrangler outlived the runner", || {
            let alive = Command::new("kill")
                .args(["-0", pid.trim()])
                .stderr(Stdio::null())
                .status();
            !alive.expect("kill").success()
        });
        let dir = read(out, "cwd");
        until("the run's directory was left", || {
            !Path::new(dir.trim()).exists()
        });
    }
}

#[test]
fn a_gateway_that_fails_says_why_without_its_secrets() {
    let tmp = tempfile::tempdir().expect("dir");
    let out = tmp.path();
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
