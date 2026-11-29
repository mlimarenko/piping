fn main() {
    let manifest = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let web = manifest.join("../../web");
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    let generated = out.join("desktop-controls");
    let status = std::process::Command::new("node")
        .current_dir(&web)
        .arg("node_modules/vite/bin/vite.js")
        .args(["build", "--config", "vite.desktop.config.ts", "--outDir"])
        .arg(&generated)
        .status()
        .expect("failed to start the desktop frontend build; install apps/web dependencies");
    assert!(status.success(), "desktop frontend build failed");
    let source = generated.join("desktop-controls.js");
    let destination = manifest.join("../ui/dist");
    std::fs::create_dir_all(&destination)
        .expect("failed to create desktop frontend output directory");
    for filename in ["desktop-controls.js", "desktop-controls.css"] {
        std::fs::copy(generated.join(filename), destination.join(filename))
            .expect("failed to copy desktop frontend output");
    }
    println!("cargo:rerun-if-changed=../../web/src");
    println!("cargo:rerun-if-changed=../../web/package.json");
    println!("cargo:rerun-if-changed=../../web/pnpm-lock.yaml");
    println!("cargo:rerun-if-changed=../../web/vite.desktop.config.ts");
    println!("cargo:rustc-env=DESKTOP_CONTROLS_JS={}", source.display());

    tauri_build::try_build(tauri_build::Attributes::new().app_manifest(
        tauri_build::AppManifest::new().commands(&[
            "get_app_version",
            "get_service_url",
            "get_services",
            "forget_service",
            "get_system_language",
            "set_service_url",
            "change_service_address",
            "show_about",
            "check_for_updates",
            "minimize_window",
            "toggle_maximize_window",
            "close_window",
            "start_window_drag",
            "show_app_menu",
            "open_external_url",
            "open_detached_window",
            "connection_monitors",
            "open_app_uri",
            "open_port_forward",
            "close_port_forward",
            "list_port_forwards",
        ]),
    ))
    .expect("failed to build Tauri desktop application");
}
