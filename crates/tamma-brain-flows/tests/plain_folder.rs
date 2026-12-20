//! `validate`, `versions` and `rollback` on a plain folder of packs in
//! another repository, run as the program itself.

use std::{fs, path::Path, process::Command};

use serde_json::{json, Value};
use tamma_brain_core::pack::REFERENCE_PACK_1_1_JSON;

fn flows(args: &[&str]) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_tamma-brain-flows"))
        .args(args)
        // Nothing of this repository may be needed.
        .current_dir(std::env::temp_dir())
        .output()
        .expect("run");
    let text = [out.stdout, out.stderr].concat();
    (
        out.status.success(),
        String::from_utf8(text).expect("UTF-8"),
    )
}

fn git(dir: &Path, args: &[&str]) {
    let ok = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .expect("git")
        .status
        .success();
    assert!(ok, "git {args:?}");
}

fn pack(version: &str, edit: impl Fn(&mut Value)) -> String {
    let mut v: Value = serde_json::from_str(REFERENCE_PACK_1_1_JSON).expect("json");
    v["pack_id"] = json!("sample");
    v["version"] = json!(version);
    edit(&mut v);
    v.to_string()
}

fn codes(text: &str) -> Vec<String> {
    let v: Value = serde_json::from_str(text).expect("json");
    let all = v.as_array().expect("array").iter();
    all.map(|f| f["code"].as_str().expect("code").to_string())
        .collect()
}

#[test]
fn a_folder_in_another_repository_is_checked() {
    let tmp = tempfile::tempdir().expect("dir");
    // The folder is not the top of its repository.
    let packs = tmp.path().join("lite");
    let dir = packs.to_str().expect("path");
    let put = |path: &str, text: &str| {
        let p = packs.join(path);
        fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        fs::write(p, text).expect("write");
    };
    let versions = || flows(&["versions", "--packs", dir, "--base", "HEAD", "--json"]);

    assert!(!flows(&["validate", "--packs", dir]).0, "no folder");
    put("README.md", "not a pack");
    assert!(!flows(&["validate", "--packs", dir]).0, "no packs");
    put("sample/1.1.0.json", &pack("1.1.0", |_| {}));
    let (ok, text) = flows(&["validate", "--packs", dir]);
    assert!(ok && text.contains("sample/1.1.0.json"), "{text}");
    assert!(
        !flows(&["validate", "--packs", dir, "a.json"]).0,
        "not both"
    );

    git(tmp.path(), &["init", "-q"]);
    git(tmp.path(), &["add", "."]);
    git(tmp.path(), &["commit", "-qm", "first"]);
    let (ok, text) = versions();
    assert!(ok, "{text}");

    // A file in the wrong place.
    put("sample/9.9.9.json", &pack("1.2.0", |_| {}));
    let (ok, text) = flows(&["validate", "--packs", dir, "--json"]);
    assert!(
        !ok && text.contains("belongs in sample/1.2.0.json"),
        "{text}"
    );
    fs::remove_file(packs.join("sample/9.9.9.json")).expect("remove");

    // A change without a new workflow version, changelog or `requires`.
    let retries = |v: &mut Value| v["workflows"][0]["stages"][0]["max_retries"] = json!(0);
    put("sample/1.1.1.json", &pack("1.1.1", retries));
    let (ok, text) = versions();
    assert!(!ok);
    assert!(
        codes(&text).contains(&"workflow-version-reused".to_string()),
        "{text}"
    );
    put(
        "sample/1.1.1.json",
        &pack("1.1.1", |v| {
            retries(v);
            let w = &mut v["workflows"][0];
            w["version"] = json!("1.1.1");
            w["changelog"] = json!("No retries.");
        }),
    );
    let (_, text) = versions();
    assert!(
        codes(&text).contains(&"requires-missing".to_string()),
        "checked with the built-in releases: {text}"
    );
    fs::remove_file(packs.join("sample/1.1.1.json")).expect("remove");

    // A published version never changes or goes.
    put("sample/1.1.0.json", &pack("1.1.0", retries));
    assert_eq!(codes(&versions().1), ["mutated"]);
    fs::remove_file(packs.join("sample/1.1.0.json")).expect("remove");
    put(
        "other/1.0.0.json",
        &pack("1.0.0", |v| v["pack_id"] = json!("other")),
    );
    let (_, text) = versions();
    assert!(codes(&text).contains(&"removed".to_string()), "{text}");
}
