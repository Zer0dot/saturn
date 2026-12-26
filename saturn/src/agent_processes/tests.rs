use super::*;

fn proc(ppid: u32, env: Env) -> Proc {
    Proc {
        ppid,
        pgrp: 0,
        tty: 0,
        start: 1,
        zombie: false,
        cpu_ticks: 0,
        shared_server: false,
        env,
    }
}

fn marked(value: &str) -> Env {
    Env::Readable {
        marker: Some(value.into()),
        display: false,
    }
}

fn plain() -> Env {
    Env::Readable {
        marker: None,
        display: false,
    }
}

#[test]
fn stat_parsing_survives_parens_and_spaces_in_comm() {
    let stat = "42 (we ird) x) S 7 40 40 34817 -1 4194560 0 0 0 0 11 4 0 0 20 0 1 0 9876 0 0";
    let parsed = parse_stat(stat).unwrap();
    assert_eq!(
        parsed,
        Stat {
            zombie: false,
            ppid: 7,
            pgrp: 40,
            tty: 34817,
            cpu_ticks: 15,
            start: 9876
        }
    );
    let zombie = stat.replace(") S 7", ") Z 7");
    assert!(parse_stat(&zombie).unwrap().zombie);
}

#[test]
fn only_unreadable_children_inherit_and_foreign_instances_never_match() {
    let procs = HashMap::from([
        (10, proc(1, plain())),
        (20, proc(10, marked("i/a"))),
        (21, proc(20, Env::Unreadable)),
        (22, proc(21, Env::Unreadable)),
        (30, proc(10, marked("other/a"))),
        (40, proc(99, marked("i/c"))),
    ]);
    let owners = attribute(&procs, &HashSet::from([0, 1, 10]), "i", 0);
    assert_eq!(owners.get(&20).map(String::as_str), Some("a"));
    assert_eq!(owners.get(&21).map(String::as_str), Some("a"));
    assert_eq!(owners.get(&22).map(String::as_str), Some("a"));
    assert_eq!(owners.get(&40).map(String::as_str), Some("c"));
    assert!(!owners.contains_key(&10));
    assert!(!owners.contains_key(&30), "copied database's marker");
}

#[test]
fn shared_hosts_interactive_processes_and_their_descendants_are_never_attributed() {
    let mut tty_pane = proc(50, marked("i/a"));
    tty_pane.tty = 34817;
    let mut gui = proc(
        1,
        Env::Readable {
            marker: Some("i/a".into()),
            display: true,
        },
    );
    gui.start = 2;
    let mut tmux = proc(1, marked("i/a"));
    tmux.shared_server = true;
    let mut user_manager = proc(1, plain());
    user_manager.shared_server = true;
    let procs = HashMap::from([
        (50, proc(1, marked("i/a"))),
        (51, tty_pane),
        (52, proc(51, marked("i/a"))),
        (60, proc(1, marked("i/a"))),
        (61, proc(60, plain())),
        (62, proc(60, marked("i/a"))),
        (70, proc(1, marked("i/a"))),
        (71, proc(70, marked("i/b"))),
        (80, gui),
        (81, proc(80, Env::Unreadable)),
        (90, tmux),
        (91, proc(1, marked("i/a"))),
        (92, proc(91, Env::Unreadable)),
        (93, proc(90, Env::Unreadable)),
        (94, proc(90, marked("i/a"))),
        (95, proc(94, Env::Unreadable)),
        (100, user_manager),
        (101, proc(100, marked("i/a"))),
    ]);
    let owners = attribute(&procs, &HashSet::from([0, 1]), "i", 0);
    let mut attributed: Vec<u32> = owners.keys().copied().collect();
    attributed.sort_unstable();
    assert_eq!(
        attributed,
        vec![91, 92, 101],
        "headless trees only; an unmarked subreaper does not hide its orphans"
    );
    let same_tty = attribute(&procs, &HashSet::from([0, 1]), "i", 34817);
    assert!(
        same_tty.contains_key(&51),
        "runtime's own terminal is not foreign"
    );
}

#[test]
fn note_is_absent_without_processes_and_compact_with_them() {
    assert_eq!(format_note(&[], 1800), None);
    let p = |pid, kept| AgentProcess {
        pid,
        ppid: 1,
        pgrp: pid,
        command: "chrome --headless --use-gl=swiftshader".into(),
        age_secs: 5,
        cpu_percent: 99.0,
        kept,
        start: 0,
    };
    let note = format_note(&[p(5, true), p(6, false), p(7, false), p(8, false)], 1800).unwrap();
    assert!(note.contains("(4)"), "{note}");
    assert!(note.contains("5 `chrome"), "{note}");
    assert!(note.contains("(kept)"), "{note}");
    assert!(note.contains("+1 more"), "{note}");
    assert!(note.contains("30 min idle"), "{note}");
    assert!(!note.contains('\n'));

    use crate::prefix::notice::tests::{assert_harmless, FORGED};
    let mut forger = p(9, false);
    forger.command = FORGED.into();
    assert_harmless(&format_note(&[forger], 1800).unwrap());
}

/// The next turn's note, stored as that turn stores it.
async fn noted(pool: &SqlitePool, id: &str, shells: &[Shell]) -> Option<String> {
    let note = changed_note(pool, id, shells, 1800).await?;
    let row = genai::chat::ChatMessage::user(note.as_str());
    let stored = db::append_history_message(pool, id, &row, None, Some("system"));
    stored.await.unwrap();
    Some(note)
}

#[tokio::test]
async fn a_shell_handle_is_named_while_it_runs_and_once_when_it_is_lost() {
    let pool = crate::test_support::pool().await;
    let id = crate::test_support::agent(&pool, "a").await.id;
    let shell = |handle: &str, running| Shell {
        handle: handle.into(),
        leader: None,
        running,
        managed: true,
    };
    let foreground = Shell {
        managed: false,
        ..shell("foreground", true)
    };
    assert_eq!(noted(&pool, &id, &[foreground]).await, None);

    for handle in ["ended", "lost"] {
        remember_shell(&pool, &id, handle).await;
    }
    let both = [shell("ended", true), shell("lost", true)];
    let running = noted(&pool, &id, &both).await.unwrap();
    assert!(running.ends_with("Running shell handles: ended, lost."));
    assert!(is_note_text(&running), "{running}");
    assert_eq!(noted(&pool, &id, &both).await, None, "no news");
    let summary = genai::chat::ChatMessage::user("summary");
    db::replace_history_with_summary(&pool, &id, &summary)
        .await
        .unwrap();
    let restated = noted(&pool, &id, &both).await;
    assert_eq!(restated.as_ref(), Some(&running), "after a compaction");

    // It ended, but its report is still on the way.
    let one = noted(&pool, &id, &[shell("ended", false), shell("lost", true)]).await;
    assert!(one.unwrap().ends_with("Running shell handles: lost."));
    let report = format!("{SHELL_REPORT}ended\n{{}}");
    let report = db::NewMessage::new(&db::MessageSender::System, &id, &report);
    db::create_message(&pool, report).await.unwrap();

    let after_restart = noted(&pool, &id, &[]).await;
    assert_eq!(
        after_restart,
        Some(format!("{NOTE_EXITED}{NOTE_LOST}lost."))
    );
    assert_eq!(noted(&pool, &id, &[]).await, None);
    assert!(given_shells(&pool, &id).await.is_empty());

    remember_shell(&pool, &id, "late").await;
    reap_terminated(&pool, &id).await;
    assert!(given_shells(&pool, &id).await.is_empty());
}

#[cfg(target_os = "linux")]
mod live {
    use super::*;
    use std::os::unix::process::ExitStatusExt;
    use std::process::{Child, Command};

    /// Kills every spawned test process even when an assertion fails.
    #[derive(Default)]
    struct Spawned(Vec<Child>);
    impl Spawned {
        fn add(&mut self, child: Child) -> u32 {
            let pid = child.id();
            self.0.push(child);
            pid
        }
    }
    impl Drop for Spawned {
        fn drop(&mut self) {
            for child in &mut self.0 {
                unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    async fn exited(child: &mut Child) -> std::process::ExitStatus {
        for _ in 0..250 {
            if let Some(status) = child.try_wait().unwrap() {
                return status;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("process {} never exited", child.id());
    }

    async fn rig() -> (SqlitePool, String) {
        let pool = crate::test_support::pool().await;
        let id = crate::test_support::agent(&pool, "bg").await.id;
        (pool, id)
    }

    fn shell_command(script: &str, marker: &str) -> Command {
        use std::os::unix::process::CommandExt;
        let mut cmd = Command::new("sh");
        cmd.env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .args(["-c", script])
            .env(OWNER_ENV, marker)
            .process_group(0);
        cmd
    }

    fn shell(script: &str, marker: &str) -> Child {
        shell_command(script, marker).spawn().unwrap()
    }

    fn have(program: &str) -> bool {
        Command::new("sh")
            .args(["-c", &format!("command -v {program}")])
            .output()
            .is_ok_and(|out| out.status.success())
    }

    /// Waits until `root` has a `sleep` descendant.
    async fn settled(root: u32) {
        let comm = |pid: u32| std::fs::read_to_string(format!("/proc/{pid}/comm"));
        let kids = |pid: u32| -> Vec<u32> {
            std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/children"))
                .unwrap_or_default()
                .split_whitespace()
                .filter_map(|p| p.parse().ok())
                .collect()
        };
        for _ in 0..250 {
            let mut tree = vec![root];
            let mut next = 0;
            while next < tree.len() && tree.len() < 64 {
                tree.extend(kids(tree[next]));
                next += 1;
            }
            if tree[1..]
                .iter()
                .any(|&p| comm(p).is_ok_and(|c| c.trim() == "sleep"))
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("{root} never started its sleep");
    }

    async fn pids(pool: &SqlitePool, agent: &str) -> Vec<u32> {
        list(pool, agent).await.iter().map(|p| p.pid).collect()
    }

    /// Lists `agent`'s processes until `done` holds, polling `tries` times.
    async fn until(
        pool: &SqlitePool,
        agent: &str,
        tries: usize,
        done: impl Fn(&[AgentProcess]) -> bool,
    ) -> Option<Vec<AgentProcess>> {
        for _ in 0..tries {
            let listed = list(pool, agent).await;
            if done(&listed) {
                return Some(listed);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        None
    }

    async fn wait_for(pool: &SqlitePool, agent: &str) {
        until(pool, agent, 100, |listed| !listed.is_empty())
            .await
            .expect("process never attributed");
    }

    #[tokio::test]
    async fn a_running_shell_is_noted_by_its_handle_and_not_by_its_pid() {
        let (pool, id) = rig().await;
        let mut spawned = Spawned::default();
        let leader = spawned.add(shell("sleep 300", &marker(&pool, &id).await.unwrap()));
        wait_for(&pool, &id).await;
        for (running, by_handle) in [(true, true), (false, false)] {
            let session = Shell {
                handle: "the-handle".into(),
                leader: Some(leader),
                running,
                managed: true,
            };
            let note = changed_note(&pool, &id, &[session], 1800).await.unwrap();
            assert_eq!(note.contains("the-handle"), by_handle, "{note}");
            assert_eq!(note.contains(&leader.to_string()), !by_handle, "{note}");
        }
    }

    #[tokio::test]
    async fn runtime_spawned_app_is_never_attributed_or_reaped() {
        let (pool, id) = rig().await;
        let mut spawned = Spawned::default();
        let mine = spawned.add(
            Command::new("sleep")
                .env_remove("DISPLAY")
                .env_remove("WAYLAND_DISPLAY")
                .arg("300")
                .env(OWNER_ENV, marker(&pool, &id).await.unwrap())
                .spawn()
                .unwrap(),
        );
        let sandbox = crate::tools::sandbox::SandboxPolicy::default();
        let mut app = crate::tools::native_exec::spawn_app("sleep 303", None, 1, &sandbox).unwrap();
        assert_eq!(pids(&pool, &id).await, vec![mine]);
        assert_eq!(reap_terminated(&pool, &id).await, 1);
        assert!(exited(&mut spawned.0[0]).await.signal().is_some());
        assert!(app.try_wait().unwrap().is_none(), "app must survive");
        app.start_kill().unwrap();
        app.wait().await.unwrap();
    }

    #[tokio::test]
    async fn term_ignoring_tree_is_killed_after_grace_including_new_forks() {
        let (pool, id) = rig().await;
        let mut spawned = Spawned::default();
        spawned.add(shell(
            "trap '' TERM; while :; do sleep 0.05; done",
            &marker(&pool, &id).await.unwrap(),
        ));
        wait_for(&pool, &id).await;
        let started = std::time::Instant::now();
        reap_with(&pool, &id, Scope::All, Duration::from_millis(300), None).await;
        let status = exited(&mut spawned.0[0]).await;
        assert!(started.elapsed() >= Duration::from_millis(300));
        assert_eq!(status.signal(), Some(libc::SIGKILL));
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            list(&pool, &id).await.is_empty(),
            "no fork outlives the reap"
        );
    }

    #[tokio::test]
    async fn guarded_reap_skips_sigkill_when_the_agent_wakes_mid_grace() {
        let (pool, id) = rig().await;
        let mut spawned = Spawned::default();
        let pid = spawned.add(shell(
            "trap '' TERM; while :; do sleep 0.05; done",
            &marker(&pool, &id).await.unwrap(),
        ));
        wait_for(&pool, &id).await;
        let agent = db::get_agent(&pool, &id).await.unwrap().unwrap();
        let guard = Guard {
            status: agent.status.clone(),
            last_activity: agent.last_activity,
        };
        let waker = {
            let (pool, id) = (pool.clone(), id.clone());
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(100)).await;
                sqlx::query("UPDATE agents SET status = 'executing' WHERE id = ?")
                    .bind(&id)
                    .execute(&pool)
                    .await
                    .unwrap();
            })
        };
        reap_with(
            &pool,
            &id,
            Scope::Unkept,
            Duration::from_millis(400),
            Some(guard),
        )
        .await;
        waker.await.unwrap();
        assert!(
            alive((pid, read_stat(pid).unwrap().start)),
            "woken agent keeps it"
        );
    }

    #[tokio::test]
    async fn readable_unmarked_and_terminal_children_make_their_host_unreapable() {
        let (pool, id) = rig().await;
        let m = marker(&pool, &id).await.unwrap();
        let mut spawned = Spawned::default();
        if !have("script") {
            eprintln!("skipped: script(1) unavailable");
            return;
        }
        let cleared = spawned.add(shell("env -i sleep 300 & wait", &m));
        let pty = spawned.add(shell("script -qec 'sleep 300' /dev/null & wait", &m));
        settled(cleared).await;
        settled(pty).await;
        let listed = pids(&pool, &id).await;
        assert!(!listed.contains(&cleared), "{listed:?}");
        assert!(!listed.contains(&pty), "{listed:?}");
        assert_eq!(reap(&pool, &id, Scope::All).await, 0);
        assert!(spawned
            .0
            .iter_mut()
            .all(|c| c.try_wait().unwrap().is_none()));
    }

    #[cfg(target_arch = "x86_64")]
    #[tokio::test]
    async fn non_dumpable_headless_child_inherits_and_is_reaped() {
        if !have("perl") {
            eprintln!("skipped: perl unavailable");
            return;
        }
        let (pool, id) = rig().await;
        let mut spawned = Spawned::default();
        // A fork already has the marker before exec. Only the child can confirm
        // PR_SET_DUMPABLE succeeded, so don't use attribution as a readiness signal.
        let dir = tempfile::tempdir().unwrap();
        let ready = dir.path().join("ready");
        let parent = spawned.add(
            shell_command(
                r#"perl -e '
                    syscall(157, 4, 0, 0, 0, 0) == 0 or die "prctl: $!";
                    mkdir "ready" or die "mkdir: $!";
                    sleep 300;
                ' & wait"#,
                &marker(&pool, &id).await.unwrap(),
            )
            .current_dir(dir.path())
            .spawn()
            .unwrap(),
        );
        tokio::time::timeout(Duration::from_secs(10), async {
            while !ready.is_dir() {
                assert!(
                    spawned.0[0].try_wait().unwrap().is_none(),
                    "fixture exited before readiness"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("child never became non-dumpable");
        let listed = list(&pool, &id).await;
        assert_eq!(listed.len(), 2, "{listed:?}");
        let child = listed
            .iter()
            .find(|p| p.ppid == parent)
            .expect("non-dumpable child attributed");
        assert!(child.command.contains("perl"), "{child:?}");
        assert_eq!(reap(&pool, &id, Scope::All).await, 2);
        assert!(exited(&mut spawned.0[0]).await.signal().is_some());
    }

    #[tokio::test]
    async fn a_kept_process_keeps_its_flag_while_briefly_unattributed() {
        let (pool, id) = rig().await;
        let dir = tempfile::tempdir().unwrap();
        let go = dir.path().join("go");
        let mut spawned = Spawned::default();
        // Hosting an `env -i` child unattributes it; `exec` keeps its identity.
        let pid = spawned.add(shell(
            &format!(
                "while [ ! -e {go} ]; do sleep 0.05; done; env -i sleep 1; exec sleep 300",
                go = go.display()
            ),
            &marker(&pool, &id).await.unwrap(),
        ));
        wait_for(&pool, &id).await;
        assert!(set_kept(&pool, &id, &[pid], true).await.unwrap().is_empty());
        std::fs::write(&go, "").unwrap();
        let listed = |l: &[AgentProcess]| l.iter().any(|p| p.pid == pid);
        let hidden = until(&pool, &id, 100, |l| !listed(l)).await;
        assert!(hidden.is_some(), "the host was never unattributed");
        let back = until(&pool, &id, 150, listed).await;
        let back = back.and_then(|l| l.into_iter().find(|p| p.pid == pid));
        assert!(back.expect("re-attributed after exec").kept);
    }

    #[tokio::test]
    async fn kept_flags_persist_in_the_database() {
        let (pool, id) = rig().await;
        let mut spawned = Spawned::default();
        let pid = spawned.add(shell("sleep 300", &marker(&pool, &id).await.unwrap()));
        wait_for(&pool, &id).await;
        assert!(set_kept(&pool, &id, &[pid], true).await.unwrap().is_empty());
        let stored = db::get_setting(&pool, &kept_key(&id))
            .await
            .unwrap()
            .unwrap();
        assert!(stored.contains(&pid.to_string()), "{stored}");
        assert!(list(&pool, &id).await[0].kept);
        reap_terminated(&pool, &id).await;
        assert!(db::get_setting(&pool, &kept_key(&id))
            .await
            .unwrap()
            .is_none());
    }
}
