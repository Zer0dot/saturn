use std::{env, fs, path::Path};

#[path = "src/render_health/file_key.rs"]
mod file_key;

fn collect(dir: &Path, keys: &mut Vec<u32>) {
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            collect(&path, keys);
        } else if kind.is_file() && path.extension().is_some_and(|ext| ext == "rs") {
            let relative = path.strip_prefix("src").unwrap().to_str().unwrap();
            keys.push(file_key::key(&relative.replace('\\', "/")));
        }
    }
}

fn main() {
    println!("cargo:rerun-if-changed=src");
    let mut keys = Vec::new();
    collect(Path::new("src"), &mut keys);
    keys.sort_unstable();
    assert!(keys[0] != 0 && keys.windows(2).all(|pair| pair[0] != pair[1]));
    let out = env::var_os("OUT_DIR").unwrap();
    fs::write(Path::new(&out).join("file_keys.rs"), format!("&{keys:?}")).unwrap();
}
