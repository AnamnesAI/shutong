use std::{env, fs, path::Path};

fn collect(root: &Path, dir: &Path, entries: &mut Vec<String>) {
    println!("cargo:rerun-if-changed={}", dir.display());
    let mut paths: Vec<_> = fs::read_dir(dir).expect("read ui/dist")
        .map(|e| e.unwrap().path()).collect();
    paths.sort();
    for path in paths {
        if path.is_dir() {
            collect(root, &path, entries);
        } else {
            println!("cargo:rerun-if-changed={}", path.display());
            let rel = path.strip_prefix(root).unwrap().to_str().unwrap();
            entries.push(format!("({rel:?}, include_bytes!({:?})),", path.to_str().unwrap()));
        }
    }
}

fn main() {
    let root = Path::new(&env::var("CARGO_MANIFEST_DIR").unwrap()).join("../../desktop/ui/dist");
    println!("cargo:rerun-if-changed={}", root.display());
    assert!(root.join("index.html").exists(), "Build desktop/ui first: npm ci && npm run build");
    let mut entries = Vec::new();
    collect(&root, &root, &mut entries);
    let out = Path::new(&env::var("OUT_DIR").unwrap()).join("ui_assets.rs");
    fs::write(out, format!("pub const UI_ASSETS: &[(&str, &[u8])] = &[{}];", entries.join("\n"))).unwrap();
}
