use std::env;
use std::error::Error;
use std::io;

fn main() -> Result<(), Box<dyn Error>> {
    println!("cargo:rerun-if-env-changed=VERSION");
    let is_release = env::var("PROFILE").is_ok_and(|profile| profile == "release");
    let version = match env::var("VERSION") {
        Ok(value) => value,
        Err(env::VarError::NotPresent) if !is_release => env::var("CARGO_PKG_VERSION")?,
        _ => return Err(io::Error::other("VERSION is required for a release build").into()),
    };
    if !product_version(&version) {
        return Err(
            io::Error::other("VERSION must be a canonical X.Y.Z or X.Y.Z-rc.N version").into(),
        );
    }
    println!("cargo:rustc-env=PIPING_PRODUCT_VERSION={version}");

    Ok(())
}

fn product_version(version: &str) -> bool {
    let Ok(parsed) = semver::Version::parse(version) else {
        return false;
    };
    if !parsed.build.is_empty() {
        return false;
    }
    let prerelease = parsed.pre.as_str();
    prerelease.is_empty()
        || prerelease.strip_prefix("rc.").is_some_and(|number| {
            !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
        })
}
