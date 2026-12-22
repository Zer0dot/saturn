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

fn rules(allow: &[&str], allow_tools: &[&str], deny: &[&str]) -> Rules {
    let owned = |list: &[&str]| list.iter().map(|s| s.to_string()).collect();
    Rules {
        allow: owned(allow),
        allow_tools: owned(allow_tools),
        deny: owned(deny),
    }
}

fn bash(command: &str, f: &Fixture) -> Verdict {
    evaluate(
        "bash",
        &json!({ "command": command }),
        &Rules::default(),
        &roots(f),
    )
}

fn kind(verdict: &Verdict) -> &'static str {
    match verdict {
        Verdict::Allow => "allow",
        Verdict::Block(_) => "block",
        Verdict::Judge(_) => "judge",
    }
}

fn blocked_by_glob(verdict: &Verdict) -> bool {
    matches!(verdict, Verdict::Block(why) if why.contains("glob"))
}

fn classify_path(raw: &str, roots: &Roots<'_>) -> Verdict {
    classify_target(raw, roots).0
}

fn script_notes(command: &str, roots: &Roots<'_>, cwd: Option<&Path>) -> Vec<String> {
    script_notes_pinned(command, roots, cwd, None)
}

fn script_evidence(command: &str, roots: &Roots<'_>, cwd: Option<&Path>) -> Option<String> {
    let notes = script_notes(command, roots, cwd);
    (!notes.is_empty()).then(|| notes.join("\n"))
}
