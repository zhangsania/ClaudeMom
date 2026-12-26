fn main() {
    // Recompile the Windows executable's icon even when only the ICO changes.
    println!("cargo:rerun-if-changed=icons/icon.ico");
    tauri_build::build()
}
