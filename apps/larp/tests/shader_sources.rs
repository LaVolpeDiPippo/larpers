#[path = "../build_support/shader_sources.rs"]
mod shader_sources;

#[test]
fn missing_replacement_sources_are_a_build_error() {
    let root = std::env::temp_dir().join(format!(
        "larp-build-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock after Unix epoch")
            .as_nanos()
    ));
    std::fs::create_dir_all(&root).expect("temporary test directory");
    let missing = root.join("missing-replacement-sources");
    let error = shader_sources::source_files(&missing).unwrap_err();
    let _ = std::fs::remove_dir_all(&root);
    assert!(error.contains("cannot read replacement shader sources"));
    assert!(error.contains(&*missing.to_string_lossy()));
}

/// AMD's Windows driver can remove the D3D12 device when a shadow query helper is
/// emitted as an out-of-line DXIL function call. Keep all replacement shader sources inline.
#[test]
fn no_replacement_keeps_a_function_out_of_line() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../shaders/replace");
    let sources: Vec<_> = shader_sources::source_files(&dir)
        .unwrap()
        .into_iter()
        .filter(|path| path.extension().is_some_and(|e| e == "hlsl" || e == "hlsli"))
        .collect();
    assert!(!sources.is_empty());
    for path in sources {
        let source = std::fs::read_to_string(&path).unwrap().replace("\r\n", "\n");
        assert!(!source.contains("[noinline]"), "{}", path.display());
    }
}

#[test]
fn an_error_while_listing_is_not_a_partial_source_set() {
    let sources = std::path::Path::new("shaders/replace");
    let entries = vec![
        Ok(sources.join("0123456789abcdef.compute.views")),
        Err(std::io::Error::other("injected read error")),
        Ok(sources.join("fedcba9876543210.pixel.hlsl")),
    ];
    let error = shader_sources::collect_paths(sources, entries.into_iter()).unwrap_err();
    assert!(error.contains("cannot enumerate replacement shader sources"));
    assert!(error.contains("injected read error"));
}

#[test]
fn a_full_listing_keeps_every_replacement_path() {
    let sources = std::path::Path::new("shaders/replace");
    let paths = vec![
        sources.join("0123456789abcdef.compute.views"),
        sources.join("fedcba9876543210.pixel.hlsl"),
    ];
    let listed = shader_sources::collect_paths(sources, paths.clone().into_iter().map(Ok)).unwrap();
    assert_eq!(listed, paths);
}
