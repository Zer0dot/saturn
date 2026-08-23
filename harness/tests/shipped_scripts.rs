//! Every script under `scripts/` must parse. `echo.toml` in particular is
//! `include_str!`'d as `saturnctl up`'s default, so a typo there would break
//! every boot while the rest of the suite stayed green.

use saturn_harness::script::Script;

fn scripts_dir() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts")
}

#[test]
fn every_shipped_script_parses() {
    let mut checked = 0;
    for entry in std::fs::read_dir(scripts_dir()).expect("scripts/ must exist") {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) != Some("toml") {
            continue;
        }
        Script::load(&path).unwrap_or_else(|e| panic!("{}: {e:#}", path.display()));
        checked += 1;
    }
    assert!(
        checked >= 2,
        "expected the shipped scripts, found {checked}"
    );
}

/// `saturnctl up` writes this constant when given no `--script`, so it must
/// both parse and still be the file everyone edits.
#[test]
fn the_default_script_compiled_into_saturnctl_is_the_one_on_disk() {
    let on_disk = std::fs::read_to_string(scripts_dir().join("echo.toml")).unwrap();
    assert_eq!(saturn_harness::DEFAULT_SCRIPT, on_disk);
    assert!(Script::parse(saturn_harness::DEFAULT_SCRIPT).is_ok());
}

/// The delegation example must not answer its own delegation: a guard that
/// also matched the delegator would make the parent reply as the helper.
#[test]
fn the_delegation_example_routes_each_turn_to_a_distinct_agent() {
    let mut s = Script::load(&scripts_dir().join("spawn-and-delegate.toml")).unwrap();

    let reply_of = |s: &mut Script, system: &str, user: &str| {
        s.next_outcome(system, user)
            .reply()
            .expect("shipped scripts answer, never fail")
            .clone()
    };

    let lead_system = "You are Lead.\nYour role: lead";
    let first = reply_of(&mut s, lead_system, "please research the answer");
    assert_eq!(first.tool_calls.len(), 1);
    assert_eq!(first.tool_calls[0].name, "spawn_agent");

    let helper_system = "You are Helper.\nYour role: researcher";
    assert_eq!(
        reply_of(&mut s, helper_system, "Find the answer.")
            .text
            .unwrap(),
        "The answer is 42."
    );
    // The lead's next turn closes its tool loop, so `last_user` is still the
    // original message — the helper's guarded line must not claim it.
    assert_eq!(
        reply_of(&mut s, lead_system, "please research the answer")
            .text
            .unwrap(),
        "Helper reported back: 42."
    );
}
