//! Embeds every pack file under `packs/` (`EMBEDDED_PACKS`), so publishing a
//! pack version is adding a file: no list to keep in step by hand.

use std::{env, fs, path::Path};

fn walk(dir: &Path, out: &mut Vec<String>, root: &Path) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    let mut paths: Vec<_> = rd.filter_map(|e| e.ok().map(|e| e.path())).collect();
    paths.sort();
    for p in paths {
        if p.is_dir() {
            walk(&p, out, root);
        } else if p.extension().is_some_and(|e| e == "json") {
            let rel = p.strip_prefix(root).expect("under root");
            out.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }
}

fn main() {
    let manifest = env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR");
    let root = Path::new(&manifest).join("packs");
    println!("cargo:rerun-if-changed=packs");
    let mut files = Vec::new();
    walk(&root, &mut files, &root);
    let mut src = String::from(
        "/// Every pack file under `packs/`, as `(path under packs/, contents)`.\npub const EMBEDDED_PACKS: &[(&str, &str)] = &[\n",
    );
    for f in &files {
        src.push_str(&format!(
            "    ({f:?}, include_str!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/packs/\", {f:?}))),\n"
        ));
    }
    src.push_str("];\n");
    let out = Path::new(&env::var("OUT_DIR").expect("OUT_DIR")).join("embedded_packs.rs");
    fs::write(out, src).expect("write embedded_packs.rs");
}
