fn main() {
    if matches!(std::env::var("CARGO_CFG_TARGET_OS").as_deref(), Ok("windows")) {
        // Tauri-build 2.8 reads TAURI_CONFIG for ProductName and
        // FileDescription. The installer/upgrade identity still depends on
        // the original configured productName. This process-local overlay
        // brands the linked PE resource before packaging or signing, while
        // leaving the parent bundler's config, identifier and binary alone.
        let mut config = std::env::var_os("TAURI_CONFIG")
            .map(|v| serde_json::from_str::<serde_json::Value>(
                v.to_str().expect("TAURI_CONFIG must be UTF-8"),
            ).expect("TAURI_CONFIG must contain JSON"))
            .unwrap_or_else(|| serde_json::json!({}));
        config.as_object_mut().expect("TAURI_CONFIG must be a JSON object")
            .insert("productName".into(), serde_json::json!("The Argonaut"));
        std::env::set_var("TAURI_CONFIG", config.to_string());
    }
    tauri_build::build()
}
