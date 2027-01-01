#[test]
fn provider_handoff() {
    let status = std::process::Command::new("python3")
        .args(["tests/handoff.py", env!("CARGO_BIN_EXE_grove-init")])
        .status()
        .expect("run provider fixture");
    assert!(status.success());
}
