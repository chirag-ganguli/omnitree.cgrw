fn main() {
    println!("cargo:rerun-if-changed=build.rs");

    #[cfg(windows)]
    {
        // Only embed UAC Admin prompt in Release builds so `cargo run` in dev stays frictionless
        if std::env::var("PROFILE").unwrap_or_default() == "release" {
            use embed_manifest::manifest::ExecutionLevel;
            use embed_manifest::{embed_manifest, new_manifest};

            let manifest =
                new_manifest("OmniTree.DiskAnalyzer").requested_execution_level(ExecutionLevel::RequireAdministrator);
            embed_manifest(manifest).expect("unable to embed Windows UAC manifest");
        }
    }
}