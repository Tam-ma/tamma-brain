//! What the runner starts: only local wrangler commands, without account
//! credentials, and nothing left behind when the runner is killed.
#![cfg(unix)]

use std::{
    fs,
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

const FAKE: &str = r#"echo "$@" >> "$FAKE_OUT/args"
env | grep -iE '^(cloudflare|cf)_' >> "$FAKE_OUT/credentials"
pwd > "$FAKE_OUT/cwd"
if [ "$1" = dev ]; then echo $$ > "$FAKE_OUT/pid.new"; mv "$FAKE_OUT/pid.new" "$FAKE_OUT/pid"; exec sleep 300; fi
"#;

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

#[test]
fn only_local_commands_run_and_killing_the_runner_stops_them() {
    let tmp = tempfile::tempdir().expect("dir");
    let out = tmp.path();
    fs::write(out.join("fake.sh"), FAKE).expect("write");
    fs::write(out.join("index.js"), "").expect("write");
    let mut runner = Command::new(env!("CARGO_BIN_EXE_tamma-brain-flows"))
        .args(["run", "dry-run", "--definition", "reference@1.1.1"])
        .args(["--workflow", "issue-to-pr", "--root", "../.."])
        .arg("--worker")
        .arg(out)
        .arg("--wrangler")
        .arg(format!("sh {}", out.join("fake.sh").display()))
        .env("FAKE_OUT", out)
        .env("CLOUDFLARE_API_TOKEN", "secret")
        .env("CLOUDFLARE_ACCOUNT_ID", "account")
        .env("CF_API_TOKEN", "secret")
        .stdout(Stdio::null())
        .spawn()
        .expect("runner");
    until("wrangler dev did not start", || out.join("pid").exists());
    runner.kill().expect("kill");
    runner.wait().expect("wait");

    let args = read(out, "args");
    let lines: Vec<&str> = args.lines().collect();
    assert_eq!(lines.len(), 3, "{args}");
    for l in &lines {
        assert!(
            l.starts_with("r2 object put ") || l.starts_with("dev --ip 127.0.0.1 "),
            "{l}"
        );
        assert!(l.contains(" --local") && !l.contains("--remote"), "{l}");
    }
    assert_eq!(read(out, "credentials"), "");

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

#[test]
fn what_cannot_run_is_one_error_line_and_exit_code_2() {
    let run = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_tamma-brain-flows"))
            .args(["run", "dry-run", "--root", "../.."])
            .args(args)
            .output()
            .expect("run");
        assert_eq!(out.status.code(), Some(2));
        String::from_utf8(out.stdout).expect("text")
    };
    let pack = ["--definition", "reference@1.1.1"];
    let flow = ["--workflow", "issue-to-pr"];
    // 1.1.1 leaves turn budgets out, which engine 1 cannot read.
    for (extra, says) in [
        (vec!["--engine", "1"], "WORKFLOW.NEEDS_GATEWAY"),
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
    assert!(text.contains("bugfix-fast, issue-to-pr"), "{text}");
    let text = run(&["--definition", "reference@9.9.9"]);
    assert!(text.contains("no such file or pack version"), "{text}");
}
