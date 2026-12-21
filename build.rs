// Embed the exact runtime distributed with our locked Topcoat version.
// Scan the build script with Topcoat's asset API so Cargo handles registry
// paths, vendored dependencies, and cross builds without a separate CLI.
fn main() {
    println!("cargo:rerun-if-changed=frontend/src/favicon.svg");
    let id = topcoat_runtime::SCRIPT.id();
    let binary = std::fs::read(std::env::current_exe().unwrap()).unwrap();
    let script = topcoat_asset::RawAsset::find_in_binary(&binary)
        .into_iter()
        .find(|asset| asset.id() == id)
        .expect("Topcoat runtime asset");
    println!("cargo:rerun-if-changed={}", script.path());
    println!("cargo:rustc-env=TOPCOAT_SCRIPT={}", script.path());
}
