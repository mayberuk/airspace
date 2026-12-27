use std::fs;
use std::path::Path;

fn manifest(path: &Path) -> toml::Value {
    toml::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}

#[test]
fn every_crate_carries_the_workspace_licence() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let workspace = manifest(&crates.parent().unwrap().join("Cargo.toml"));
    assert_eq!(
        workspace["workspace"]["package"]
            .get("license")
            .and_then(toml::Value::as_str),
        Some("AGPL-3.0-only")
    );

    let mut seen = 0;
    for entry in fs::read_dir(crates).unwrap() {
        let path = entry.unwrap().path().join("Cargo.toml");
        if !path.exists() {
            continue;
        }
        let inherited = manifest(&path)["package"]
            .get("license")
            .and_then(|license| license.get("workspace"))
            .and_then(toml::Value::as_bool);
        assert_eq!(inherited, Some(true), "{}", path.display());
        seen += 1;
    }
    assert!(seen >= 17, "only {seen} manifests were read");
}
