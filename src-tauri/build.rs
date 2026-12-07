fn main() {
    // Tauri embeds these desktop assets in the development executable.
    println!("cargo:rerun-if-changed=icons");
    println!("cargo:rerun-if-changed=Info.plist");
    tauri_build::build()
}
