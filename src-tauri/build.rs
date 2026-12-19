//! 文件功能：Cargo 构建脚本。
fn main() {
    println!("cargo:rerun-if-changed=icons/icon.ico");
    println!("cargo:rerun-if-env-changed=STATIC_VCRUNTIME");
    let mut attributes = tauri_build::Attributes::new();
    // Older CLI versions still inject this variable. Translate it into the
    // supported API while preserving the CLI's selected linking behavior.
    if let Some(value) = std::env::var_os("STATIC_VCRUNTIME") {
        std::env::remove_var("STATIC_VCRUNTIME");
        attributes = attributes.windows_attributes(
            tauri_build::WindowsAttributes::new().static_vc_runtime(value != "false"),
        );
    }
    tauri_build::try_build(attributes).expect("Tauri build failed");
}
