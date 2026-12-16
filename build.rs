// Embed the exact runtime distributed with our locked Topcoat version.
// Scan the build script with Topcoat's asset API so Cargo handles registry
// paths, vendored dependencies, and cross builds without a separate CLI.
fn main() {
    println!("cargo:rerun-if-changed=frontend/src/favicon.svg");
    println!("cargo:rerun-if-env-changed=IRON_SHIELD_GIT_SHA");
    println!("cargo:rerun-if-changed=.git/HEAD");
    let revision = std::env::var("IRON_SHIELD_GIT_SHA")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            std::process::Command::new("git")
                .args(["rev-parse", "--short=12", "HEAD"])
                .output()
                .ok()
                .filter(|o| o.status.success())
                .and_then(|o| String::from_utf8(o.stdout).ok())
                .map(|s| s.trim().to_owned())
        })
        .unwrap_or_else(|| "unknown".to_owned());
    let revision =
        if revision.chars().all(|c| c.is_ascii_hexdigit()) && (7..=40).contains(&revision.len()) {
            revision
        } else {
            "unknown".to_owned()
        };
    println!("cargo:rustc-env=IRON_SHIELD_REVISION={revision}");
    let id = topcoat_runtime::SCRIPT.id();
    let binary = std::fs::read(std::env::current_exe().unwrap()).unwrap();
    let script = topcoat_asset::RawAsset::find_in_binary(&binary)
        .into_iter()
        .find(|asset| asset.id() == id)
        .expect("Topcoat runtime asset");
    println!("cargo:rerun-if-changed={}", script.path());
    println!("cargo:rustc-env=TOPCOAT_SCRIPT={}", script.path());
}
