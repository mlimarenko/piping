//! Product release identity grammar.
//!
//! One grammar defines the release string a deployment may claim: the value of
//! `VERSION` that `build.rs` bakes into the crate's `PRODUCT_VERSION`, and the
//! browser build version the web image embeds through `VITE_APP_VERSION`. The
//! relay accepts a browser release only when it satisfies this grammar, so a
//! tab cannot invent an identity outside the release scheme both images use.
//!
//! `build.rs` includes this module directly so build and runtime share the rule.

/// Longest accepted release string. The build identities are short; the bound
/// stops an oversized value from becoming a metric label candidate at all.
pub const MAX_RELEASE_CHARS: usize = 80;

/// Canonical release: `X.Y.Z` or `X.Y.Z-rc.N`, with no build metadata.
///
/// This is the `VERSION` rule `build.rs` enforces for a release build:
/// leading zeroes, extra components, `v` prefixes, other pre-release tags and
/// `+metadata` are all rejected instead of normalised.
pub fn is_canonical_release(value: &str) -> bool {
    if value.is_empty() || value.len() > MAX_RELEASE_CHARS {
        return false;
    }
    let Ok(parsed) = semver::Version::parse(value) else {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_canonical_stable_and_rc_releases() {
        for value in [
            "1.0.0",
            "1.0.129",
            "2.10.123",
            "1.0.0-rc.21686",
            "1.0.0-rc.0",
        ] {
            assert!(is_canonical_release(value), "{value}");
        }
    }

    #[test]
    fn rejects_anything_outside_the_release_grammar() {
        for value in [
            "",
            "v1.0.0",
            "01.0.0",
            "1.0",
            "1.0.0.0",
            "1.0.0-rc.01",
            "1.0.0-rc.x",
            "1.0.0-rc.1.extra",
            "1.0.0-beta.1",
            "1.0.0+build",
            "1.0.0\n",
            " 1.0.0",
        ] {
            assert!(!is_canonical_release(value), "{value:?}");
        }
    }

    /// A numeric pre-release identifier is unbounded in semver and in the build
    /// grammar; only the total length is bounded.
    #[test]
    fn accepts_a_long_numeric_rc_identifier() {
        let long = "1.0.0-rc.99999999999999999999999";
        assert!(long.len() <= MAX_RELEASE_CHARS);
        assert!(is_canonical_release(long));
    }

    #[test]
    fn rejects_an_oversized_release() {
        let oversized = format!("1.0.0-rc.{}", "1".repeat(MAX_RELEASE_CHARS));
        assert!(oversized.len() > MAX_RELEASE_CHARS);
        assert!(!is_canonical_release(&oversized));
    }
}
