use super::*;
use serde_json::json;

mod paths;
mod scripts;
mod tiers;

struct Fixture {
    _dir: tempfile::TempDir,
    ws: PathBuf,
    outside: PathBuf,
    protected: ProtectedPaths,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("secret.txt"), "x").unwrap();
    let db = dir.path().join("saturn.db");
    std::fs::write(&db, "").unwrap();
    let protected = ProtectedPaths::from_config(&[db.to_string_lossy().into_owned()]);
    Fixture {
        ws: std::fs::canonicalize(ws).unwrap(),
        outside: std::fs::canonicalize(outside).unwrap(),
        protected,
        _dir: dir,
    }
}

fn roots(f: &Fixture) -> Roots<'_> {
    Roots::new([f.ws.clone()], Some(f.ws.clone()), &f.protected)
}

fn bash(command: &str, f: &Fixture) -> Verdict {
    evaluate(
        "bash",
        &json!({ "command": command }),
        &Rules::default(),
        &roots(f),
    )
}
