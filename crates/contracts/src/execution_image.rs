//! Configured OCI references and the immutable result of runner-side resolution.

use serde::{Deserialize, Serialize};

/// Policy applied while resolving an EE, not again when dispatching its snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImagePullPolicy {
    Always,
    IfNotPresent,
    Never,
}

/// The mutable tag or immutable manifest selected by the EE configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageSelector {
    Tag(String),
    Digest(String),
}

/// A validated reference using Docker's canonical repository spelling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfiguredImage {
    pub repository: String,
    pub selector: ImageSelector,
}

impl ConfiguredImage {
    pub fn reference(&self) -> String {
        match &self.selector {
            ImageSelector::Tag(tag) => format!("{}:{tag}", self.repository),
            ImageSelector::Digest(digest) => format!("{}@{digest}", self.repository),
        }
    }
}

/// Authenticated request to the runner owning the execution image store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolveImageRequest {
    pub protocol_version: u16,
    pub image: String,
    pub pull_policy: ImagePullPolicy,
}

/// Only this immutable repository/manifest pair may enter an accepted snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolveImageResponse {
    pub requested_image: String,
    pub image: String,
    pub image_digest: String,
}

impl ResolveImageResponse {
    pub fn validate_for(&self, request: &ResolveImageRequest) -> Result<(), &'static str> {
        let configured = parse_image_reference(&request.image)?;
        validate_resolved_image(&self.image, &self.image_digest)?;
        if self.requested_image != request.image || self.image != configured.repository {
            return Err("Execution image resolution does not match its request");
        }
        if let ImageSelector::Digest(digest) = &configured.selector
            && digest != &self.image_digest
        {
            return Err("Execution image resolution changed the requested digest");
        }
        Ok(())
    }
}

/// Accept an explicit tag or SHA256 manifest reference; never imply `latest`.
pub fn parse_image_reference(value: &str) -> Result<ConfiguredImage, &'static str> {
    const INVALID: &str = "Execution image requires an explicit tag or lowercase sha256 digest";
    if value.is_empty()
        || value.len() > 512
        || !value.is_ascii()
        || value
            .bytes()
            .any(|byte| byte.is_ascii_whitespace() || byte.is_ascii_control())
    {
        return Err(INVALID);
    }
    let (repository, selector) = if let Some((repository, digest)) = value.split_once('@') {
        if !valid_digest(digest) {
            return Err(INVALID);
        }
        (repository, ImageSelector::Digest(digest.to_owned()))
    } else {
        let (repository, tag) = value.rsplit_once(':').ok_or(INVALID)?;
        if tag.is_empty()
            || tag.len() > 128
            || !tag
                .bytes()
                .next()
                .is_some_and(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            || !tag
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
        {
            return Err(INVALID);
        }
        (repository, ImageSelector::Tag(tag.to_owned()))
    };
    Ok(ConfiguredImage {
        repository: normalize_repository(repository)?,
        selector,
    })
}

/// Validate the stored pair without interpreting a Docker image ID as a manifest.
pub fn validate_resolved_image(repository: &str, digest: &str) -> Result<(), &'static str> {
    if normalize_repository(repository)? != repository {
        return Err("Resolved execution image repository must be canonical");
    }
    if !valid_digest(digest) {
        return Err("Resolved execution image requires a lowercase sha256 manifest digest");
    }
    Ok(())
}

fn valid_digest(value: &str) -> bool {
    value.strip_prefix("sha256:").is_some_and(|digest| {
        digest.len() == 64
            && digest
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    })
}

fn normalize_repository(value: &str) -> Result<String, &'static str> {
    const INVALID: &str = "Execution image repository is invalid";
    if value.is_empty() || value.len() > 255 || !value.is_ascii() {
        return Err(INVALID);
    }
    let mut components = value.split('/');
    let first = components.next().ok_or(INVALID)?;
    let has_registry =
        value.contains('/') && (first == "localhost" || first.contains('.') || first.contains(':'));
    let (registry, path) = if has_registry {
        let path: Vec<_> = components.collect();
        if path.is_empty() || !valid_registry(first) {
            return Err(INVALID);
        }
        (
            if first == "index.docker.io" {
                "docker.io"
            } else {
                first
            },
            path,
        )
    } else {
        ("docker.io", value.split('/').collect())
    };
    if path.is_empty() || path.iter().any(|part| !valid_component(part)) {
        return Err(INVALID);
    }
    let repository = if registry == "docker.io" && path.len() == 1 {
        format!("docker.io/library/{}", path[0])
    } else {
        format!("{registry}/{}", path.join("/"))
    };
    if repository.len() > 255 {
        return Err(INVALID);
    }
    Ok(repository)
}

fn valid_registry(value: &str) -> bool {
    let host = if let Some((host, port)) = value.split_once(':') {
        if !port.bytes().all(|byte| byte.is_ascii_digit())
            || !port.parse::<u16>().is_ok_and(|port| port > 0)
        {
            return false;
        }
        host
    } else {
        value
    };
    host.split('.').all(|label| {
        !label.is_empty()
            && label.as_bytes()[0].is_ascii_alphanumeric()
            && label.as_bytes()[label.len() - 1].is_ascii_alphanumeric()
            && label
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
    })
}

fn valid_component(value: &str) -> bool {
    let bytes = value.as_bytes();
    let alphanumeric = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
    if bytes.is_empty() || !alphanumeric(bytes[0]) {
        return false;
    }
    let mut index = 0;
    while index < bytes.len() {
        if alphanumeric(bytes[index]) {
            index += 1;
            continue;
        }
        match bytes[index] {
            b'.' => index += 1,
            b'_' => {
                index += 1;
                if bytes.get(index) == Some(&b'_') {
                    index += 1;
                }
            }
            b'-' => {
                while bytes.get(index) == Some(&b'-') {
                    index += 1;
                }
            }
            _ => return false,
        }
        if !bytes.get(index).is_some_and(|byte| alphanumeric(*byte)) {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_tags_use_native_repository_spelling() {
        for (input, canonical) in [
            ("busybox:1.37", "docker.io/library/busybox:1.37"),
            ("my.image:v1", "docker.io/library/my.image:v1"),
            ("localhost:v1", "docker.io/library/localhost:v1"),
            ("team/ansible:release", "docker.io/team/ansible:release"),
            (
                "index.docker.io/ansible:release",
                "docker.io/library/ansible:release",
            ),
            (
                "localhost:5000/team/ansible:v1",
                "localhost:5000/team/ansible:v1",
            ),
            (
                "registry.example/team/a__b-c.d:_v1",
                "registry.example/team/a__b-c.d:_v1",
            ),
        ] {
            assert_eq!(parse_image_reference(input).unwrap().reference(), canonical);
        }
    }

    #[test]
    fn explicit_digest_remains_immutable() {
        let digest = format!("sha256:{}", "a".repeat(64));
        let configured = parse_image_reference(&format!("busybox@{digest}")).unwrap();
        assert_eq!(configured.repository, "docker.io/library/busybox");
        assert_eq!(configured.selector, ImageSelector::Digest(digest));
    }

    #[test]
    fn ambiguous_and_malformed_references_are_rejected() {
        for input in [
            "busybox",
            "team/image",
            "registry.example:5000/image",
            "image:",
            " image:tag",
            "image:tag\n",
            "user:password@registry.example/image:tag",
            "registry.example:0/image:v1",
            "registry.example:65536/image:v1",
            "registry.example:port/image:v1",
            "registry.example//image:v1",
            "team/image..name:v1",
            "team/image___name:v1",
            "team/image_:v1",
            "Image:v1",
            "image:-tag",
            "image@sha256:abc",
            "image@sha512:abc",
        ] {
            assert!(parse_image_reference(input).is_err(), "{input}");
        }
        for input in [
            format!("image:tag@sha256:{}", "a".repeat(64)),
            format!("image@sha256:{}", "A".repeat(64)),
            format!("image:{}", "t".repeat(129)),
        ] {
            assert!(parse_image_reference(&input).is_err(), "{input}");
        }
    }

    #[test]
    fn resolver_response_is_bound_to_the_requested_reference() {
        let request = ResolveImageRequest {
            protocol_version: crate::playbook_runner::RUNNER_CONTRACT_VERSION,
            image: "team/ansible:release".into(),
            pull_policy: ImagePullPolicy::Never,
        };
        let mut response = ResolveImageResponse {
            requested_image: request.image.clone(),
            image: "docker.io/team/ansible".into(),
            image_digest: format!("sha256:{}", "a".repeat(64)),
        };
        assert!(response.validate_for(&request).is_ok());
        response.image = "docker.io/foreign/ansible".into();
        assert!(response.validate_for(&request).is_err());
        response.image = "docker.io/team/ansible".into();
        response.requested_image = "team/ansible:other".into();
        assert!(response.validate_for(&request).is_err());
        response.requested_image = request.image.clone();
        let pinned = ResolveImageRequest {
            image: format!("team/ansible@sha256:{}", "b".repeat(64)),
            ..request
        };
        response.requested_image = pinned.image.clone();
        assert!(response.validate_for(&pinned).is_err());
    }

    #[test]
    fn resolved_pairs_require_canonical_repository() {
        let digest = format!("sha256:{}", "a".repeat(64));
        assert!(validate_resolved_image("docker.io/library/busybox", &digest).is_ok());
        assert!(validate_resolved_image("busybox", &digest).is_err());
        assert!(validate_resolved_image("index.docker.io/busybox", &digest).is_err());
        assert!(validate_resolved_image("docker.io/library/busybox", "sha256:bad").is_err());
    }
}
