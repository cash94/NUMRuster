use std::{
    env, fs,
    path::{Path, PathBuf},
};

fn collect(dir: &Path, files: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).expect("read web/public") {
        let entry = entry.unwrap();
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            collect(&entry.path(), files);
        } else if kind.is_file() {
            files.push(entry.path());
        }
    }
}

fn main() {
    let root = Path::new("web/public");
    println!("cargo:rerun-if-changed=web/public");
    let mut files = Vec::new();
    for name in ["css", "js", "img"] {
        collect(&root.join(name), &mut files);
    }
    files.sort();
    let mut code = String::from(
        "fn asset(path: &str) -> Option<(&'static str, &'static [u8])> {\nmatch path {\n",
    );
    for file in files {
        let mime = match file.extension().and_then(|s| s.to_str()) {
            Some("css") => "text/css; charset=utf-8",
            Some("js") => "text/javascript; charset=utf-8",
            Some("svg") => "image/svg+xml",
            Some("ico") => "image/x-icon",
            Some("png") => "image/png",
            _ => continue,
        };
        let key = file
            .strip_prefix(root)
            .unwrap()
            .to_str()
            .unwrap()
            .replace('\\', "/");
        code.push_str(&format!(
            "\"/{key}\" => Some(({mime:?}, include_bytes!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/web/public/{key}\")))),\n"
        ));
    }
    code.push_str("_ => None,\n}\n}\n");
    fs::write(
        PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("assets.rs"),
        code,
    )
    .unwrap();
}
