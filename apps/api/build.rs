use std::env;
use std::error::Error;
use std::io;
use std::path::PathBuf;
use std::process::Command;

const PUBLIC_KEY_ENV: &str = "PIPING_LICENSE_BAKED_PUBLIC_KEY_PEM";

fn main() -> Result<(), Box<dyn Error>> {
    println!("cargo:rerun-if-env-changed={PUBLIC_KEY_ENV}");
    let is_release = env::var("PROFILE").is_ok_and(|profile| profile == "release");

    let manifest_directory = env::var_os("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .ok_or_else(|| io::Error::other("CARGO_MANIFEST_DIR must be set by Cargo"))?;
    let private_site_proof = manifest_directory.join("migrations/0035_site_ownership_proof.sql");
    println!("cargo:rustc-check-cfg=cfg(private_site_proof_migration)");
    println!("cargo:rerun-if-changed={}", private_site_proof.display());
    if private_site_proof.is_file() {
        println!("cargo:rustc-cfg=private_site_proof_migration");
    }
    let validator = manifest_directory
        .join("../..")
        .join("scripts/validate-license-public-key.sh");
    println!("cargo:rerun-if-changed={}", validator.display());

    let has_public_key = env::var_os(PUBLIC_KEY_ENV).is_some_and(|value| !value.is_empty());
    if !has_public_key && !is_release {
        return Ok(());
    }
    if !has_public_key {
        return Err(
            io::Error::other(format!("{PUBLIC_KEY_ENV} is required for a release build")).into(),
        );
    }

    let status = Command::new("bash")
        .arg(&validator)
        .status()
        .map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("failed to run {}: {error}", validator.display()),
            )
        })?;
    if !status.success() {
        return Err(io::Error::other(format!(
            "{} rejected the release public key with {status}",
            validator.display()
        ))
        .into());
    }

    Ok(())
}
