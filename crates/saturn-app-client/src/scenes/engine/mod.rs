// Only static trusted code goes into the frame; source arrives over postMessage.
pub const SRCDOC: &str = concat!(
    include_str!("shell.html"),
    include_str!("worker.js"),
    include_str!("renderer.js"),
    include_str!("media.js"),
    include_str!("bridge.js"),
    "</script>"
);

#[cfg(all(test, not(target_arch = "wasm32")))]
#[test]
#[ignore = "manual browser diagnostic: requires Node, playwright-core and Chromium"]
fn paired_scene_shares_input_and_state_without_network_access() {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let mut child = Command::new("node")
        .arg("-e")
        .arg(include_str!("smoke.cjs"))
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(SRCDOC.as_bytes())
        .unwrap();
    assert!(child.wait().unwrap().success());
}
