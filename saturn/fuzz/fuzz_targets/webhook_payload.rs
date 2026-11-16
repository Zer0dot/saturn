#![no_main]
//! Inbound webhook rendering never echoes credential or reserved headers.

use libfuzzer_sys::fuzz_target;
use saturn::fuzz_api::render_webhook_payload;

#[derive(arbitrary::Arbitrary, Debug)]
struct Input {
    headers: Vec<(String, Vec<u8>)>,
    body: Vec<u8>,
}

fuzz_target!(|input: Input| {
    let out = render_webhook_payload(&input.headers, &input.body);
    // Header values can't hold '\n', so the first "\nBody:\n" ends the header block.
    let (head, _) = out.split_once("\nBody:\n").expect("body section");
    let (_, headers) = head.split_once("Headers:\n").expect("headers section");
    for line in headers.lines() {
        let name = line.trim_start().split(':').next().unwrap_or("");
        assert!(
            name != "authorization" && name != "cookie" && !name.starts_with("x-saturn-webhook-"),
            "{line:?}"
        );
    }
});
