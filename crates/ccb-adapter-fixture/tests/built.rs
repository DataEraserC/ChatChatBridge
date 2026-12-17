#[test]
fn fixture_binary_is_available_to_integration_tests() {
    let path = env!("CARGO_BIN_EXE_ccb-adapter-fixture");
    assert!(std::path::Path::new(path).exists(), "missing {path}");
}
