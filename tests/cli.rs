use std::{fs, path::Path, process::Command};

fn binary(root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_numruster"));
    cmd.args(["--data-dir"]).arg(root);
    for var in ["HOST_RUTOR", "PORT_RUTOR", "PROXY_RUTOR", "USEPROXY_RUTOR"] {
        cmd.env_remove(var);
    }
    cmd
}

#[test]
fn command_line_overrides_env_and_yaml_without_leaking_keys() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    fs::write(
        dir.join("config.yml"),
        "port: 2222\ntmdbtoken: 'Bearer hidden123'\naigkey: 'hidden456'\n",
    )
    .unwrap();
    for (env, flags, expected) in [
        (None, vec![], "2222"),
        (Some("3333"), vec![], "3333"),
        (Some("3333"), vec!["-p", "4444"], "4444"),
    ] {
        let mut command = binary(dir);
        if let Some(port) = env {
            command.env("PORT_RUTOR", port);
        }
        let out = command.arg("--check-config").args(flags).output().unwrap();
        assert!(out.status.success());
        assert!(String::from_utf8_lossy(&out.stdout).contains(expected));
        for stream in [out.stdout, out.stderr] {
            assert!(!String::from_utf8_lossy(&stream).contains("hidden"));
        }
    }
    assert!(!dir.join("db").exists());
}

#[test]
fn refuses_start_without_both_keys_and_leaves_go_database_untouched() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    for (config, missing) in [("aigkey: a", "tmdbtoken"), ("tmdbtoken: b", "aigkey")] {
        fs::write(dir.join("config.yml"), config).unwrap();
        let output = binary(dir).arg("--serve-only").output().unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains(missing));
        assert!(!dir.join("db").exists());
    }
    fs::create_dir(dir.join("db")).unwrap();
    let legacy = dir.join("db/numparser.db");
    fs::write(&legacy, b"original data").unwrap();
    fs::write(dir.join("aig.key"), "synthetic").unwrap();
    let output = binary(dir).args(["--job", "collections"]).output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(fs::read(&legacy).unwrap(), b"original data");
    assert!(
        fs::read(dir.join("db/numruster.sqlite3"))
            .unwrap()
            .starts_with(b"SQLite format 3")
    );
}
