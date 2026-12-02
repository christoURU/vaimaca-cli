use vaimaca_protocol::VaimacaConfig;

#[test]
fn example_toml_parses_and_validates() {
    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let example_path = manifest_dir.join("../../vaimaca.example.toml");
    let cfg = VaimacaConfig::from_file(&example_path)
        .expect("vaimaca.example.toml must parse and validate cleanly");
    assert!(cfg.providers.len() >= 18);
    assert!(cfg.providers.contains_key("claude_pro"));
    assert!(cfg.providers.contains_key("agy_pro"));
    assert!(cfg.providers.contains_key("local_ollama"));
}
