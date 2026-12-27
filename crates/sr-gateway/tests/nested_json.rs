//! RUSTSEC-2026-0650: with `raw_value` on (sqlx turns it on for the server), old serde_json started
//! a fresh recursion budget inside a specially named string value, so one small frame could run
//! the stack out and abort the process. A stack overflow cannot be caught, so the parse runs in a
//! child process and a crash is a failed test.

use std::process::Command;

use sr_gateway::{MAX_MESSAGE, Payload};

const CHILD: &str = "SR_NESTED_JSON_CHILD";
const NAME: &str = "a_nested_frame_does_not_crash_the_parser";
/// Arrays around each string level; under serde_json's own limit of 128.
const ARRAYS: usize = 120;
const LEVELS: usize = 14;

fn nested_frame() -> String {
    let open = "[".repeat(ARRAYS);
    let close = "]".repeat(ARRAYS);
    let mut inner = "null".to_owned();
    for _ in 0..LEVELS {
        let quoted = serde_json::to_string(&inner).unwrap();
        inner = format!("{open}{{\"$serde_json::private::RawValue\":{quoted}}}{close}");
    }
    format!("{{\"op\":1,\"d\":{inner}}}")
}

#[test]
fn a_nested_frame_does_not_crash_the_parser() {
    if std::env::var_os(CHILD).is_some() {
        let frame = nested_frame();
        assert!(frame.len() <= MAX_MESSAGE, "the gateway would accept it");
        // Half a server worker's stack. Returning at all is the point: an error is fine.
        std::thread::Builder::new()
            .stack_size(1 << 20)
            .spawn(move || drop(serde_json::from_str::<Payload>(&frame)))
            .unwrap()
            .join()
            .unwrap();
        return;
    }
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", NAME])
        .env(CHILD, "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && stdout.contains("1 passed"),
        "the parsing process failed: {}",
        out.status
    );
}
