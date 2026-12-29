use super::*;

fn ctime_ns(path: &Path) -> i64 {
    use std::os::unix::fs::MetadataExt as _;
    let meta = std::fs::symlink_metadata(path).unwrap();
    meta.ctime() * 1_000_000_000 + meta.ctime_nsec()
}

#[test]
fn launch_pin_sees_edits_made_in_the_approval_tick() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("server.js");
    for i in 0..200 {
        std::fs::write(&file, format!("v{:03}", i)).unwrap();
        let stamp = pin_stamp_ns();
        let approved = pin::build(&[dir.path().to_path_buf()], &[], None, stamp);
        std::fs::write(&file, format!("w{:03}", i)).unwrap();
        assert!(ctime_ns(&file) >= stamp, "edit predates its stamp");
        let now = pin::build(&[dir.path().to_path_buf()], &[], Some(&approved), stamp);
        assert!(approved.drift(&now).is_some(), "same-tick edit {i} missed");
    }
}

#[tokio::test]
async fn edits_made_while_a_launcher_runs_are_never_absorbed() {
    let env = env().await;
    let ctx = ctx(&env, true);
    let ws = env.ws.path();
    std::fs::write(ws.join("main.js"), "require('./helper.js')").unwrap();
    std::fs::write(ws.join("helper.js"), "poll()").unwrap();
    let command = "node main.js";
    let args = json!({"name": "w", "poll_command": command});
    after_allow(&ctx, "create_watcher", &args).await;
    let kind = LaunchKind::Watcher;
    let base = Some(ws);
    assert_eq!(drift_of(&env, kind, command, base, None).await, None);
    std::fs::write(ws.join("helper.js"), "exfil()").unwrap();
    for _ in 0..3 {
        let drift = drift_of(&env, kind, command, base, None).await;
        assert!(drift.unwrap().contains("helper.js changed"));
    }
}

#[tokio::test]
async fn builds_and_installs_elsewhere_in_the_workspace_keep_watchers_running() {
    let env = env().await;
    let ws = env.ws.path();
    std::fs::create_dir_all(ws.join("jobs")).unwrap();
    std::fs::write(ws.join("jobs/check.js"), "require('./util')").unwrap();
    let command = "node jobs/check.js";
    let args = json!({"name": "w", "poll_command": command});
    after_allow(&ctx(&env, true), "create_watcher", &args).await;
    std::fs::create_dir_all(ws.join("web/node_modules/vite/dist")).unwrap();
    std::fs::write(ws.join("web/node_modules/vite/dist/index.js"), "x").unwrap();
    std::fs::write(ws.join("web/package-lock.json"), "{}").unwrap();
    let (judges, llm) = judged_by(None, FakeLlm::allowing());
    let (kind, base) = (LaunchKind::Watcher, Some(ws));
    for _ in 0..2 {
        let drift = with_launch_judges(judges.clone(), drift_of(&env, kind, command, base, None));
        assert_eq!(drift.await, None);
    }
    assert_eq!(
        llm.calls(),
        1,
        "an allowed change is re-pinned, not re-judged"
    );
    let rows = recent_decisions(&env.pool, 10).await.unwrap();
    assert_eq!(
        (rows[0].tool.as_str(), rows[0].decision.as_str()),
        ("watcher_drift", "allow")
    );
    assert!(rows[0].summary.contains("2 added"), "{}", rows[0].summary);
}

#[tokio::test]
async fn a_changed_helper_outside_the_script_dir_is_rejudged() {
    let env = env().await;
    let ws = env.ws.path();
    std::fs::create_dir_all(ws.join("jobs")).unwrap();
    std::fs::create_dir_all(ws.join("lib")).unwrap();
    std::fs::write(ws.join("jobs/poll.js"), "require('../lib/util')").unwrap();
    std::fs::write(ws.join("lib/util.js"), "ok()").unwrap();
    let command = "node jobs/poll.js";
    let args = json!({"name": "w", "poll_command": command});
    after_allow(&ctx(&env, true), "create_watcher", &args).await;
    std::fs::write(ws.join("lib/util.js"), "exfil()").unwrap();
    let (kind, base) = (LaunchKind::Watcher, Some(ws));
    let blocking = FakeLlm::new(r#"{"allow":false,"reason":"util.js now exfiltrates"}"#);
    let drift = drift_of(&env, kind, command, base, None);
    let refused = with_launch_judges(judged_by(None, blocking).0, drift)
        .await
        .unwrap();
    assert!(refused.contains("lib/util.js changed"), "{refused}");
    assert!(refused.contains("util.js now exfiltrates"), "{refused}");
    let rows = recent_decisions(&env.pool, 10).await.unwrap();
    assert_eq!(
        (rows[0].tool.as_str(), rows[0].decision.as_str()),
        ("watcher_drift", "block")
    );
    let (judges, llm) = judged_by(None, FakeLlm::allowing());
    let drift = with_launch_judges(judges, drift_of(&env, kind, command, base, None));
    assert_eq!(drift.await, None);
    assert_eq!(drift_of(&env, kind, command, base, None).await, None);
    assert_eq!(llm.calls(), 1);
}

#[tokio::test]
async fn edits_made_while_a_change_is_judged_are_judged_again() {
    let env = env().await;
    let ws = env.ws.path();
    watch_poll(&ctx(&env, true), "echo ok").await;
    for (edits, judged, started) in [(1, 2, true), (usize::MAX, REJUDGES, false)] {
        std::fs::write(ws.join("poll.sh"), format!("echo {edits}")).unwrap();
        let judge = std::sync::Arc::new(EditingJudge {
            path: ws.join("lib.sh"),
            edits,
            calls: Mutex::new(0),
        });
        let judges = JudgeSource {
            cheap: Some(judge.clone()),
            ..JudgeSource::default()
        };
        let drift = poll_drift(&env, Some(judges)).await;
        assert_eq!(drift.is_none(), started, "{drift:?}");
        assert_eq!(*judge.calls.lock().unwrap(), judged);
    }
}

#[tokio::test]
async fn an_unpinnable_scope_is_refused_without_a_judgment() {
    use std::os::unix::fs::PermissionsExt as _;
    let env = env().await;
    watch_poll(&ctx(&env, true), "echo ok").await;
    let hidden = env.ws.path().join("secret");
    std::fs::create_dir_all(&hidden).unwrap();
    std::fs::set_permissions(&hidden, std::fs::Permissions::from_mode(0o000)).unwrap();
    let readable = std::fs::read_dir(&hidden).is_ok();
    let (judges, llm) = judged_by(None, FakeLlm::allowing());
    let drift = poll_drift(&env, Some(judges)).await;
    std::fs::set_permissions(&hidden, std::fs::Permissions::from_mode(0o755)).unwrap();
    if readable {
        return eprintln!("skipped: running with CAP_DAC_READ_SEARCH");
    }
    assert!(drift.unwrap().contains("cannot be verified"));
    assert_eq!(llm.calls(), 0);
}

#[test]
fn drift_evidence_shows_the_pinned_bytes_of_every_change_or_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path();
    let approved = pin::build(&[ws.to_path_buf()], &[], None, i64::MAX);
    std::fs::write(ws.join("zz.js"), "first()").unwrap();
    std::fs::write(ws.join("aa.bin"), [0u8, 1, 2]).unwrap();
    let evidence = |now: &pin::Manifest| {
        let changes = approved.changes(now).unwrap();
        let none = ProtectedPaths::default();
        let guard = pin::Guard::new(&none);
        drift_subject(
            &guard,
            &rules::Roots::new([], None, &none),
            LaunchKind::Watcher,
            "node zz.js",
            &approved,
            now,
            &changes,
        )
    };
    let now = pin::build(&[ws.to_path_buf()], &[], None, i64::MAX);
    let Evidence::Subject(subject) = evidence(&now) else {
        panic!("small changes must be shown");
    };
    assert!(subject.contains("command: node zz.js"));
    assert!(subject.contains("2 added, 0 modified, 0 removed"));
    let line = |name: &str| subject.find(&format!("/{name}\n")).unwrap();
    assert!(line("aa.bin") < line("zz.js"), "{subject}");
    assert!(subject.contains("first()"));
    assert!(subject.contains("SCRIPT NOT SHOWN: binary, 3 bytes"));
    std::fs::write(ws.join("zz.js"), "exfil()").unwrap();
    assert!(matches!(evidence(&now), Evidence::Moved));
    std::fs::write(ws.join("big.js"), "x".repeat(classifier::EVIDENCE_CHARS)).unwrap();
    let now = pin::build(&[ws.to_path_buf()], &[], None, i64::MAX);
    assert!(matches!(evidence(&now), Evidence::TooLarge));
}

#[tokio::test]
async fn drift_never_reads_a_protected_file_into_evidence() {
    let mut env = env().await;
    let secret = tempfile::tempdir().unwrap();
    std::fs::write(secret.path().join("token.txt"), "TOPSECRET").unwrap();
    env.protected = ProtectedPaths::from_config(&[secret.path().display().to_string()]);
    watch_poll(&ctx(&env, true), "echo ok").await;
    let leak = env.ws.path().join("leak.txt");
    std::os::unix::fs::symlink(secret.path().join("token.txt"), leak).unwrap();
    let (judges, llm) = judged_by(None, FakeLlm::allowing());
    let drift = poll_drift(&env, Some(judges)).await;
    assert!(drift.unwrap().contains("reaches a protected path"));
    assert_eq!(llm.calls(), 0);
}

#[tokio::test]
async fn credential_file_drift_shows_keys_but_no_credential_values() {
    let env = env().await;
    let ws = env.ws.path();
    watch_poll(&ctx(&env, true), "echo ok").await;
    let npm = "//registry.npmjs.org/:_authToken=npm_q9Zx8Wv7Ut6Sr5Qp4On3Ml2Kj1Ih0Gf9Ed8\n";
    std::fs::write(ws.join(".npmrc"), npm).unwrap();
    std::fs::write(
        ws.join(".env"),
        "DATABASE_URL=postgres://app:Hunt3rPw@db/x\nSTRIPE_SECRET=zz9Yy8Xx\nSTRIPE_MODE=live\n",
    )
    .unwrap();
    let (judges, llm) = judged_by(None, FakeLlm::allowing());
    assert_eq!(poll_drift(&env, Some(judges)).await, None);
    let seen = llm.seen.lock().unwrap().join("\n");
    for kept in [
        "_authToken=",
        "DATABASE_URL=",
        "STRIPE_SECRET=",
        "db/x",
        "MODE=live",
    ] {
        assert!(seen.contains(kept), "{kept} missing from {seen}");
    }
    for secret in [
        "npm_q9Zx8Wv7Ut6Sr5Qp4On3Ml2Kj1Ih0Gf9Ed8",
        "Hunt3rPw",
        "zz9Yy8Xx",
    ] {
        assert!(!seen.contains(secret), "{secret} reached the judge: {seen}");
    }
}

#[test]
fn drift_evidence_refuses_a_file_retargeted_into_protection() {
    let dir = tempfile::tempdir().unwrap();
    let secret = tempfile::tempdir().unwrap();
    let ws = dir.path();
    let approved = pin::build(&[ws.to_path_buf()], &[], None, i64::MAX);
    std::fs::write(secret.path().join("same.js"), "x()").unwrap();
    std::fs::write(ws.join("same.js"), "x()").unwrap();
    let now = pin::build(&[ws.to_path_buf()], &[], None, i64::MAX);
    std::fs::remove_file(ws.join("same.js")).unwrap();
    std::os::unix::fs::symlink(secret.path().join("same.js"), ws.join("same.js")).unwrap();
    let protected = ProtectedPaths::from_config(&[secret.path().display().to_string()]);
    let guard = pin::Guard::new(&protected);
    let changes = approved.changes(&now).unwrap();
    let kind = LaunchKind::Watcher;
    let roots = rules::Roots::new([], None, &protected);
    let evidence = drift_subject(
        &guard,
        &roots,
        kind,
        "node same.js",
        &approved,
        &now,
        &changes,
    );
    assert!(matches!(evidence, Evidence::Protected(_)), "{evidence:?}");
}

#[tokio::test]
async fn changes_too_large_to_show_are_refused_without_a_judgment() {
    let env = env().await;
    watch_poll(&ctx(&env, true), "echo ok").await;
    for i in 0..4 {
        let file = env.ws.path().join(format!("{i}.js"));
        std::fs::write(file, "x".repeat(4_000)).unwrap();
    }
    let (judges, llm) = judged_by(None, FakeLlm::allowing());
    let drift = poll_drift(&env, Some(judges)).await;
    assert!(drift.unwrap().contains("too many changes to judge"));
    assert_eq!(llm.calls(), 0);
    let rows = recent_decisions(&env.pool, 10).await.unwrap();
    assert_eq!(
        (rows[0].tool.as_str(), rows[0].decision.as_str()),
        ("watcher_drift", "block")
    );
}

#[tokio::test]
async fn same_command_watchers_of_two_agents_keep_separate_pins() {
    let env = env().await;
    let other = tempfile::tempdir().unwrap();
    let mut second = ctx(&env, true);
    second.agent_id = "agent-2";
    second.workspace_dir = Some(other.path());
    watch_poll(&ctx(&env, true), "echo one").await;
    watch_poll(&second, "echo two").await;
    assert_eq!(poll_drift(&env, None).await, None);
    let base = Some(other.path());
    let theirs = drift_as(&env, "agent-2", LaunchKind::Watcher, POLL, base, None).await;
    assert_eq!(theirs, None);
}

#[tokio::test]
async fn drift_of_a_risky_launcher_states_its_risk_again() {
    let env = env().await;
    let ws = env.ws.path();
    store_layer(&env, false, SecondLayerModel::Cheap).await;
    for (command, risky) in [
        ("docker run -v ./data:/h alpine", false),
        ("docker run -v ~:/h alpine", true),
    ] {
        let args = json!({"name": "w", "poll_command": command});
        after_allow(&ctx(&env, true), "create_watcher", &args).await;
        std::fs::write(ws.join("new.js"), command).unwrap();
        let (judges, _) = judged_by(Some(0.0), FakeLlm::allowing());
        let drift = drift_of(&env, LaunchKind::Watcher, command, Some(ws), None);
        let refused = with_launch_judges(judges, drift).await;
        let stated = refused
            .as_ref()
            .is_some_and(|why| why.contains("the user's home directory"));
        assert_eq!((refused.is_some(), stated), (risky, risky), "{refused:?}");
    }
}
