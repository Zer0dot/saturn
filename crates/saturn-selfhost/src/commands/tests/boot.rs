use super::*;

#[test]
fn data_is_a_block_disk_not_virtiofs() {
    let spec = build_vm_spec_for(&test_cfg(), &fixed_secrets(), Path::new("/rootfs"), "linux");
    // /data must be a guest-owned block device (so the agent user can own
    // files rootless), not a virtiofs mount — no virtiofs mounts by default.
    assert!(spec.mounts.is_empty());
    let data = &spec.disks[0];
    assert_eq!(data.id, "data");
    assert_eq!(data.image, PathBuf::from("/home/u/.saturn/data.img"));
    assert_eq!(data.guest, PathBuf::from("/data"));
    assert!(!data.read_only);
}

#[test]
fn init_script_mounts_data_disk_tmpfs_then_seeds_hosts_and_execs() {
    let spec = build_vm_spec_for(&test_cfg(), &fixed_secrets(), Path::new("/rootfs"), "linux");
    let script = spec.entrypoint.last().unwrap();
    // First disk is /dev/vda mounted at /data; /tmp is a tmpfs; both before
    // the hosts seed and the final exec, in that order.
    let mount_data = script.find("mount -t ext4 /dev/vda /data").unwrap();
    let tmpfs = script.find("mount -t tmpfs tmpfs /tmp").unwrap();
    let v4 = script.find("127.0.0.1 localhost").unwrap();
    let v6 = script.find("::1 localhost").unwrap();
    // The resolver seed is what lets the guest reach LLM/integration hosts;
    // it must land in /etc/resolv.conf before the entrypoint exec.
    let resolv = script
        .find("nameserver 1.1.1.1\\nnameserver 8.8.8.8\\n' > /etc/resolv.conf")
        .unwrap();
    let exec = script.find("exec /usr/local/bin/entrypoint.sh").unwrap();
    assert!(mount_data < exec && tmpfs < exec && v4 < exec && v6 < exec && resolv < exec);
    assert!(mount_data < v4, "mounts come before the hosts seed");
}

fn workspace_mount(guest: &str, writable: bool) -> Mount {
    Mount {
        host: PathBuf::from("/home/u/project"),
        guest: PathBuf::from(guest),
        writable,
    }
}

#[test]
fn spec_populates_mounts_from_config() {
    let m = workspace_mount("/data/workspace/project", true);
    let spec = build_vm_spec_for(
        &cfg_with_mounts(vec![m.clone()]),
        &fixed_secrets(),
        Path::new("/rootfs"),
        "linux",
    );
    assert_eq!(spec.mounts, vec![m]);
    // /data stays a block disk regardless of extra virtio-fs shares.
    assert_eq!(spec.disks[0].guest, PathBuf::from("/data"));
}

#[test]
fn no_mounts_omits_the_mounts_note_key() {
    let spec = build_vm_spec_for(&test_cfg(), &fixed_secrets(), Path::new("/rootfs"), "linux");
    assert!(
        !spec
            .env
            .iter()
            .any(|(k, _)| k == "SATURN_WORKSPACE__MOUNTS_NOTE"),
        "no mounts => no note key => byte-identical prompt"
    );
}

#[test]
fn mounts_note_lists_guest_paths_with_rw_ro_wording() {
    let spec = build_vm_spec_for(
        &cfg_with_mounts(vec![
            workspace_mount("/data/workspace/pr80-share", true),
            workspace_mount("/data/workspace/docs", false),
        ]),
        &fixed_secrets(),
        Path::new("/rootfs"),
        "linux",
    );
    let env: std::collections::HashMap<_, _> = spec.env.iter().cloned().collect();
    let note = &env["SATURN_WORKSPACE__MOUNTS_NOTE"];
    assert!(note.contains("/data/workspace/pr80-share (read-write)"));
    assert!(note.contains("/data/workspace/docs (read-only)"));
    assert!(note.contains("absolute paths"));
    // The composed note must survive the boot-env renderer's quoting rules.
    assert!(crate::bootenv::render_env_file(&spec.env).is_ok());
}

#[test]
fn init_script_mounts_share_plain_then_idmapped_bind_before_exec() {
    let spec = build_vm_spec_for(
        &cfg_with_mounts(vec![workspace_mount("/data/workspace/project", true)]),
        &fixed_secrets(),
        Path::new("/rootfs"),
        "linux",
    );
    let script = spec.entrypoint.last().unwrap();
    let data = script.find("mount -t ext4 /dev/vda /data").unwrap();
    let proc = script.find("mount -t proc proc /proc").unwrap();
    let share = script
        .find("mount -t virtiofs mnt0 '/data/workspace/project' 2>/dev/null")
        .unwrap();
    let bind = script
        .find(
            "mount --bind '/data/workspace/project' '/data/workspace/project' \
             -o X-mount.idmap=b:0:1001:1",
        )
        .unwrap();
    let check = script
        .find("[ x$(stat -c %u '/data/workspace/project' 2>/dev/null) = x1001 ]")
        .unwrap();
    // The share's abort clause, not the boot preamble's earlier `|| exit 1`.
    let abort = check + script[check..].find("|| exit 1").unwrap();
    let tmpfs = script.find("mount -t tmpfs tmpfs /tmp").unwrap();
    let exec = script.find("exec /usr/local/bin/entrypoint.sh").unwrap();
    // Plain mount before the idmapped bind (attach on a fresh superblock races
    // the async FUSE INIT), bind before the uid check, all before tmpfs + exec.
    assert!(data < proc && proc < share, "proc mount precedes the share");
    assert!(share < bind && bind < check && check < abort);
    assert!(tmpfs < data && abort < exec);
    // The inverted idmap direction (EOVERFLOW) must never be emitted.
    assert!(!script.contains("b:1001:0:1"));
}

#[test]
fn init_script_share_falls_back_to_read_only_when_idmap_fails() {
    let spec = build_vm_spec_for(
        &cfg_with_mounts(vec![workspace_mount("/data/workspace/project", true)]),
        &fixed_secrets(),
        Path::new("/rootfs"),
        "linux",
    );
    let script = spec.entrypoint.last().unwrap();
    // A failed bind or a root uid that doesn't remap falls back to a visible
    // read-only share; the double umount clears the possibly-stacked pair.
    // Only a wholly-unmountable share aborts init.
    assert!(script.contains(
        "mount -t virtiofs mnt0 '/data/workspace/project' 2>/dev/null \
         && mount --bind '/data/workspace/project' '/data/workspace/project' \
         -o X-mount.idmap=b:0:1001:1 2>/dev/null \
         && [ x$(stat -c %u '/data/workspace/project' 2>/dev/null) = x1001 ] \
         || { umount '/data/workspace/project' 2>/dev/null; \
         umount '/data/workspace/project' 2>/dev/null; \
         mount -t virtiofs mnt0 '/data/workspace/project' -o ro; } || exit 1"
    ));
}

#[test]
fn init_script_writable_share_verifies_idmap_root_uid() {
    let spec = build_vm_spec_for(
        &cfg_with_mounts(vec![workspace_mount("/data/workspace/project", true)]),
        &fixed_secrets(),
        Path::new("/rootfs"),
        "linux",
    );
    let script = spec.entrypoint.last().unwrap();
    // An attach that silently doesn't take leaves a mounted-but-unwritable rw
    // share; the root-uid check turns that into a visible read-only fallback.
    assert!(script.contains("[ x$(stat -c %u '/data/workspace/project' 2>/dev/null) = x1001 ]"));
}

#[test]
fn init_script_ro_share_mounts_ro_then_best_effort_idmap_bind() {
    let spec = build_vm_spec_for(
        &cfg_with_mounts(vec![workspace_mount("/data/workspace/docs", false)]),
        &fixed_secrets(),
        Path::new("/rootfs"),
        "linux",
    );
    let script = spec.entrypoint.last().unwrap();
    assert!(script.contains(
        "mount -t virtiofs mnt0 '/data/workspace/docs' -o ro || exit 1; \
         mount --bind '/data/workspace/docs' '/data/workspace/docs' \
         -o ro,X-mount.idmap=b:0:1001:1 2>/dev/null || true"
    ));
}

#[test]
fn init_script_contains_no_double_quotes() {
    // libkrun ships argv via the kernel cmdline wrapped in unescaped quotes;
    // an embedded `"` re-splits argv and truncates the init script.
    let spec = build_vm_spec_for(
        &cfg_with_mounts(vec![
            workspace_mount("/data/workspace/project", true),
            workspace_mount("/data/workspace/docs", false),
        ]),
        &fixed_secrets(),
        Path::new("/rootfs"),
        "linux",
    );
    assert!(!spec.entrypoint.last().unwrap().contains('"'));
}

#[test]
fn every_spec_env_value_renders_shell_safe() {
    // The real env (ROLE, hex secrets, /data/state paths) must all pass the
    // boot-file renderer — no value needs quoting, so the sourced file is safe.
    let spec = build_vm_spec_for(&test_cfg(), &fixed_secrets(), Path::new("/rootfs"), "linux");
    assert!(crate::bootenv::render_env_file(&spec.env).is_ok());
}

#[test]
fn linux_carries_a_readonly_boot_share_at_the_boot_dir() {
    let spec = build_vm_spec_for(&test_cfg(), &fixed_secrets(), Path::new("/rootfs"), "linux");
    let BootEnv::Share(share) = &spec.boot_env else {
        panic!("linux must deliver the boot env over a virtio-fs share");
    };
    assert_eq!(
        share.host,
        PathBuf::from("/nonexistent/run/saturn-selfhost/boot")
    );
    assert_eq!(share.guest, PathBuf::from("/run/saturn-boot"));
    assert!(!share.writable, "boot share must be read-only");
    // Linux must NOT emit the macOS syscall-mount helpers or drive mounts
    // through them — it uses the util-linux `mount` command.
    let script = spec.entrypoint.last().unwrap();
    assert!(!script.contains("m(){"), "no syscall mounter on linux");
    assert!(!script.contains("um "), "no syscall umount on linux");
}

#[test]
fn scrub_boot_secrets_removes_env_and_block_image() {
    // Both plaintext carriers must be gone after scrub, on every up() exit.
    let dir = tmp_scratch();
    let boot = dir.join("boot");
    crate::bootenv::stage(&boot, &[("SATURN_SESSION__SECRET".into(), "a".repeat(64))]).unwrap();
    let image = dir.join("bootenv.img");
    fs::write(&image, b"secret ext4 bytes").unwrap();
    assert!(boot.join("env.sh").exists() && image.exists());
    scrub_boot_secrets(&boot, &image);
    assert!(!boot.join("env.sh").exists(), "staged env must be removed");
    assert!(!image.exists(), "block image must be removed");
    // Idempotent: a Linux run has no image, so a second call must not error.
    scrub_boot_secrets(&boot, &image);
}

#[test]
fn macos_carries_the_boot_env_as_a_readonly_block_image() {
    // HVF attaches only the root virtio-fs tag, so macOS delivers the env over
    // a virtio-block image the guest mounts by device node.
    let spec = build_vm_spec_for(&test_cfg(), &fixed_secrets(), Path::new("/rootfs"), "macos");
    let BootEnv::Block(disk) = &spec.boot_env else {
        panic!("macos must deliver the boot env over a block image");
    };
    assert_eq!(disk.guest, PathBuf::from("/run/saturn-boot"));
    assert!(disk.read_only, "boot-env image must be read-only");
    assert_eq!(
        disk.image,
        PathBuf::from("/nonexistent/run/saturn-selfhost/bootenv.img")
    );
    // The block boot-env is added after the data disks, so its guest node is
    // the next letter; macOS mounts it through the syscall helper (util-linux
    // `mount` is rejected there), read-only (MS_RDONLY flag 1).
    let script = spec.entrypoint.last().unwrap();
    assert!(
        script.contains("m(){"),
        "macos must define the syscall mounter"
    );
    assert!(script.contains("m /dev/vdb /run/saturn-boot ext4 1 || exit 1"));
    assert!(
        script.contains("m /dev/vda /data ext4 0"),
        "data via the helper"
    );
    assert!(
        !script.contains("mount -t virtiofs bootenv"),
        "macos must not use a virtio-fs boot share"
    );
    assert!(
        !script.contains('"'),
        "no double-quote may reach the guest kernel cmdline"
    );
}

#[test]
fn macos_rejects_mounts_but_linux_and_empty_are_allowed() {
    let mounts = vec![workspace_mount("/data/workspace/p", true)];
    assert!(reject_unsupported_mounts("macos", &mounts).is_err());
    assert!(reject_unsupported_mounts("macos", &[]).is_ok());
    assert!(reject_unsupported_mounts("linux", &mounts).is_ok());
}

#[test]
fn init_script_sources_then_umounts_boot_env_before_any_work() {
    let spec = build_vm_spec_for(
        &cfg_with_mounts(vec![workspace_mount("/data/workspace/project", true)]),
        &fixed_secrets(),
        Path::new("/rootfs"),
        "linux",
    );
    let script = spec.entrypoint.last().unwrap();
    let mount_boot = script
        .find("mount -t virtiofs bootenv /run/saturn-boot -o ro || exit 1")
        .unwrap();
    let source = script.find(". /run/saturn-boot/env.sh || exit 1").unwrap();
    let umount = script.find("umount /run/saturn-boot").unwrap();
    let mount_data = script.find("mount -t ext4 /dev/vda /data").unwrap();
    let share = script.find("mount -t virtiofs mnt0").unwrap();
    let exec = script.find("exec /usr/local/bin/entrypoint.sh").unwrap();
    // mount → source → umount, and all of it before /data, the user share,
    // and the entrypoint exec — the secret file is gone before Saturn starts.
    assert!(mount_boot < source && source < umount);
    assert!(umount < mount_data && mount_data < share && share < exec);
}

#[test]
fn init_script_has_no_secret_material() {
    // The init script IS the sole cmdline argv; no secret value may appear in
    // it (they ride the sourced boot file, never the world-readable cmdline).
    let spec = build_vm_spec_for(&test_cfg(), &fixed_secrets(), Path::new("/rootfs"), "linux");
    let script = spec.entrypoint.last().unwrap();
    assert!(!script.contains(&"aa".repeat(32)), "session secret leaked");
    assert!(!script.contains(&"bb".repeat(32)), "credentials key leaked");
    assert!(!script.contains("SATURN_SESSION__SECRET"));
    assert!(!script.contains("SATURN_CREDENTIALS__KEY"));
}

#[test]
fn no_argv_entry_carries_secret_material() {
    // Belt-and-suspenders over the whole argv (what libkrun serializes onto
    // the guest kernel cmdline): grep every entry for the secret values.
    let spec = build_vm_spec_for(&test_cfg(), &fixed_secrets(), Path::new("/rootfs"), "linux");
    for arg in &spec.entrypoint {
        assert!(!arg.contains(&"aa".repeat(32)));
        assert!(!arg.contains(&"bb".repeat(32)));
    }
}

#[test]
fn cmdline_budget_accepts_a_two_mount_spec() {
    let spec = build_vm_spec_for(
        &cfg_with_mounts(vec![
            workspace_mount("/data/workspace/project", true),
            workspace_mount("/data/workspace/docs", false),
        ]),
        &fixed_secrets(),
        Path::new("/rootfs"),
        "linux",
    );
    check_cmdline_budget(&spec).unwrap();
}

#[test]
fn cmdline_budget_rejects_an_oversized_mount_set() {
    // The kernel silently truncates an overlong cmdline and the guest init
    // never runs — the guard must fail loud before boot instead.
    let long = "x".repeat(48);
    let mounts = (0..6)
        .map(|n| workspace_mount(&format!("/data/workspace/{long}-{n}"), true))
        .collect();
    let spec = build_vm_spec_for(
        &cfg_with_mounts(mounts),
        &fixed_secrets(),
        Path::new("/rootfs"),
        "linux",
    );
    let err = check_cmdline_budget(&spec).unwrap_err();
    assert!(err.to_string().contains("--mount"));
}

#[test]
fn init_script_tags_shares_in_add_order() {
    let spec = build_vm_spec_for(
        &cfg_with_mounts(vec![
            workspace_mount("/data/workspace/a", true),
            workspace_mount("/data/workspace/b", true),
        ]),
        &fixed_secrets(),
        Path::new("/rootfs"),
        "linux",
    );
    let script = spec.entrypoint.last().unwrap();
    let m0 = script.find("mnt0 '/data/workspace/a'").unwrap();
    let m1 = script.find("mnt1 '/data/workspace/b'").unwrap();
    assert!(m0 < m1, "tag order must match libkrun add order");
}

#[test]
fn init_script_has_no_user_share_lines_without_mounts() {
    let spec = build_vm_spec_for(&test_cfg(), &fixed_secrets(), Path::new("/rootfs"), "linux");
    let script = spec.entrypoint.last().unwrap();
    // The bootenv share is always present; only user shares (mnt*/proc) are
    // absent with no --mount.
    assert!(!script.contains("mnt0"));
    assert!(!script.contains("mount -t proc"));
}

#[test]
fn hostile_guest_path_is_quoted_not_executed() {
    let spec = build_vm_spec_for(
        &cfg_with_mounts(vec![workspace_mount(
            "/data/workspace/x;touch /pwned",
            true,
        )]),
        &fixed_secrets(),
        Path::new("/rootfs"),
        "linux",
    );
    let script = spec.entrypoint.last().unwrap();
    // The metacharacters survive only inside single quotes — never as a command.
    assert!(script.contains("'/data/workspace/x;touch /pwned'"));
    assert!(!script.contains("; touch /pwned"));
}

#[test]
fn mount_warning_states_write_access() {
    let w = mount_warning(&workspace_mount("/data/workspace/p", true));
    assert!(w.contains("read AND WRITE") && w.contains("/home/u/project"));
    let ro = mount_warning(&workspace_mount("/data/workspace/p", false));
    assert!(ro.contains("read ") && !ro.contains("WRITE"));
}
