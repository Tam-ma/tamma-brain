//! `validate`, `versions` and `rollback` on a plain folder of packs in
//! another repository, run as the program itself.

use std::{fs, path::Path, process::Command};
use tamma_brain_core::sample;

use serde_json::{json, Value};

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
    let mut v: Value = serde_json::from_str(sample::V1_1_0).expect("json");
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
    let (ok, text) = flows(&["versions", "--packs", dir, "--base", "HEAD", "--first"]);
    assert!(!ok && text.contains("already has packs"), "{text}");

    // A file in the wrong place.
    put("sample/9.9.9.json", &pack("1.2.0", |_| {}));
    let (ok, text) = flows(&["validate", "--packs", dir, "--json"]);
    assert!(
        !ok && text.contains("belongs in sample/1.2.0.json"),
        "{text}"
    );
    let (ok, text) = versions();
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

/// A folder with one committed pack, below the top of its repository.
fn repository() -> (tempfile::TempDir, std::path::PathBuf) {
    let tmp = tempfile::tempdir().expect("dir");
    let packs = tmp.path().join("lite");
    fs::create_dir_all(packs.join("sample")).expect("mkdir");
    fs::write(packs.join("sample/1.1.0.json"), pack("1.1.0", |_| {})).expect("write");
    git(tmp.path(), &["init", "-q"]);
    git(tmp.path(), &["add", "."]);
    git(tmp.path(), &["commit", "-qm", "first"]);
    (tmp, packs)
}

/// A renamed folder must not pass as a new one.
#[test]
fn a_base_without_the_folder_fails_unless_it_is_the_first() {
    let (tmp, packs) = repository();
    let moved = tmp.path().join("packs");
    fs::rename(&packs, &moved).expect("rename");
    let dir = moved.to_str().expect("path");
    let args = ["versions", "--packs", dir, "--base", "HEAD", "--json"];
    let (ok, text) = flows(&args);
    assert!(
        !ok && text.contains("has no packs in this folder"),
        "{text}"
    );
    // Really the first ones: checked as new versions.
    let (ok, text) = flows(&[&args[..], &["--first"]].concat());
    assert!(!ok);
    assert!(
        codes(&text).contains(&"changelog-missing".to_string()),
        "{text}"
    );
    assert!(!flows(&["versions", "--packs", dir, "--base", "nope"]).0);
}

#[test]
fn nothing_in_a_pack_folder_is_passed_over() {
    let (_tmp, packs) = repository();
    let dir = packs.to_str().expect("path");
    let validate = || flows(&["validate", "--packs", dir]);
    assert!(validate().0);
    let good = pack("1.2.0", |_| {});
    for name in ["sample/1.2.0.JSON", "sample/1.2.0.josn", "1.2.0.json"] {
        fs::write(packs.join(name), &good).expect("write");
        assert!(!validate().0, "{name}");
        fs::remove_file(packs.join(name)).expect("remove");
    }
    fs::create_dir(packs.join("sample/more")).expect("mkdir");
    assert!(!validate().0, "a folder in a pack folder");
    fs::remove_dir(packs.join("sample/more")).expect("remove");
    assert!(validate().0);

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let (other, theirs) = repository();
        let outside = other.path().join("1.2.0.json");
        fs::write(&outside, &good).expect("write");
        let refused = |link: &Path| {
            let (ok, text) = validate();
            assert!(!ok, "{text}");
            fs::remove_file(link).expect("remove");
        };
        let link = packs.join("sample/1.2.0.json");
        symlink(&outside, &link).expect("link");
        refused(&link);
        let link = packs.join("sample/.DS_Store");
        symlink(&outside, &link).expect("link");
        refused(&link);
        let link = packs.join("linked");
        symlink(theirs.join("sample"), &link).expect("link");
        refused(&link);
        let link = other.path().join("lite-link");
        symlink(&packs, &link).expect("link");
        assert!(!flows(&["validate", "--packs", link.to_str().expect("path")]).0);
        // A name that git quotes, and that is not a path here.
        let odd = packs.join("sample\\1.1.0.json");
        fs::write(&odd, &good).expect("write");
        refused(&odd);
    }
}

#[test]
fn what_finder_and_explorer_leave_is_not_in_the_way() {
    let (tmp, packs) = repository();
    let dir = packs.to_str().expect("path");
    for name in [".DS_Store", "Thumbs.db", "desktop.ini", "._1.0.0.json"] {
        fs::write(packs.join("sample").join(name), [0u8, 159]).expect("write");
    }
    let (ok, text) = flows(&["validate", "--packs", dir]);
    assert!(ok, "{text}");
    let (ok, text) = flows(&["versions", "--packs", dir, "--base", "HEAD"]);
    assert!(ok, "{text}");
    // Also once they are committed.
    git(tmp.path(), &["add", "-fA"]);
    git(tmp.path(), &["commit", "-qm", "with leftovers"]);
    let (ok, text) = flows(&["versions", "--packs", dir, "--base", "HEAD"]);
    assert!(ok, "{text}");
    // Any other hidden file is still an error.
    fs::write(packs.join("sample/.1.2.0.json.swp"), "").expect("write");
    assert!(!flows(&["validate", "--packs", dir]).0);
}

#[test]
fn flags_that_would_be_ignored_are_refused() {
    let (_tmp, packs) = repository();
    let dir = packs.to_str().expect("path");
    for args in [
        &["validate", "--packs", dir, "--root", "."][..],
        &["validate", "--packs", dir, "--packs", dir],
        &["validate", "--packs", dir, "--first"],
        &["validate", "--first"],
        &["release", "--check", "--packs", dir],
        &["store", "--packs", dir],
        &["validate", "--packs", dir, "--base", "HEAD"],
        &["versions", "--packs", dir, "--base", "HEAD", "--write"],
        &["release", "--check", "extra"],
    ] {
        let (ok, text) = flows(args);
        assert!(!ok && text.contains("usage:"), "{args:?}: {text}");
    }
}

#[test]
fn a_rollback_is_written_into_the_folder() {
    let (_tmp, packs) = repository();
    let dir = packs.to_str().expect("path");
    let newer = pack("1.1.1", |v| {
        let w = &mut v["workflows"][0];
        w["stages"][0]["max_retries"] = json!(0);
        w["version"] = json!("1.1.1");
        w["changelog"] = json!("No retries.");
        w["requires"] = json!({"engine": ">=3", "gateway": ">=0.2.0"});
    });
    fs::write(packs.join("sample/1.1.1.json"), newer).expect("write");
    let args = [
        "rollback", "--packs", dir, "--pack", "sample", "--to", "1.1.0", "--note", "Back.",
        "--write",
    ];
    let (ok, text) = flows(&args);
    assert!(ok, "{text}");
    assert!(packs.join("sample/1.1.2.json").is_file(), "{text}");
    let (ok, text) = flows(&["versions", "--packs", dir, "--base", "HEAD"]);
    assert!(ok, "{text}");
}

/// From inside the repository, with a relative folder.
#[test]
fn a_relative_folder_works() {
    let (tmp, _packs) = repository();
    for (cwd, dir) in [("", "lite"), ("lite", "."), ("lite/sample", "..")] {
        let out = Command::new(env!("CARGO_BIN_EXE_tamma-brain-flows"))
            .args(["versions", "--packs", dir, "--base", "HEAD"])
            .current_dir(tmp.path().join(cwd))
            .output()
            .expect("run");
        assert!(out.status.success(), "{cwd} {dir}: {out:?}");
    }
}
