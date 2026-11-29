use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};

use crate::errors::AppError;

/// Process-wide SSRF escape-hatch, set once at startup from
/// `security.ssrf_allow_private` via [`set_ssrf_allow_private`]. Defaults to
/// `false` (fail-closed): if startup never applies the config, private and
/// internal addresses stay blocked.
static SSRF_ALLOW_PRIVATE: AtomicBool = AtomicBool::new(false);

/// Apply the configured SSRF escape-hatch. Called once at bootstrap. Logs a
/// loud warning when the guard is disabled so an accidental production setting
/// is visible in the logs.
pub fn set_ssrf_allow_private(allow: bool) {
    SSRF_ALLOW_PRIVATE.store(allow, Ordering::Relaxed);
    if allow {
        tracing::warn!(
            target: "piping_backend::contexts::shared::ssrf",
            "SSRF guard disabled (security.ssrf_allow_private=true): outbound \
             requests may resolve to private/internal addresses. Never enable \
             this in a user-facing deployment."
        );
    }
}

/// Returns `true` if the IP address is a private, loopback, link-local,
/// multicast, broadcast, special-purpose, or cloud-metadata address that must
/// never be reachable from user-controlled URLs.
///
/// IPv6 transition forms are classified by the IPv4 address they carry,
/// because that is what the peer reaches once the transition mechanism
/// translates the packet:
///
/// - IPv4-mapped `::ffff:0:0/96` ([`Ipv6Addr::to_ipv4_mapped`]);
/// - NAT64 well-known prefix `64:ff9b::/96` (RFC 6052), IPv4 in the last
///   32 bits;
/// - 6to4 `2002::/16` (RFC 3056), IPv4 in bits 16..48;
/// - IPv4-compatible `::/96` (RFC 4291, deprecated), IPv4 in the last 32 bits.
///
/// The local-use NAT64 prefix `64:ff9b:1::/48` (RFC 8215) is refused as a
/// whole: its operator-chosen prefix length makes the embedded address
/// ambiguous, and the block is not a global destination.
///
/// Setting `security.ssrf_allow_private=true`
/// (`PIPING_SECURITY__SSRF_ALLOW_PRIVATE`) disables the check; this is strictly
/// an escape hatch for hermetic environments (e.g. a stage demo where the
/// observability poller must hit a co-deployed Prometheus on a private network)
/// and must never be set in user-facing production.
pub fn is_private_or_internal_ip(addr: IpAddr) -> bool {
    if SSRF_ALLOW_PRIVATE.load(Ordering::Relaxed) {
        return false;
    }
    match addr {
        IpAddr::V4(v4) => is_private_or_internal_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(v4) = embedded_ipv4(v6) {
                return is_private_or_internal_v4(v4);
            }
            let [first, ..] = v6.segments();
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                // link-local: fe80::/10
                || (first & 0xffc0) == 0xfe80
                // unique-local: fc00::/7
                || (first & 0xfe00) == 0xfc00
                // local-use NAT64: 64:ff9b:1::/48
                || is_nat64_local_use(v6)
        }
    }
}

fn is_private_or_internal_v4(v4: Ipv4Addr) -> bool {
    let [first, second, ..] = v4.octets();
    v4.is_loopback()
        || v4.is_private()
        || v4.is_link_local()
        || v4.is_unspecified()
        || v4.is_multicast()
        || v4.is_broadcast()
        // 0.0.0.0/8 "this network": some stacks treat a nonzero member
        // of the block as the local host.
        || first == 0
        // 100.64.0.0/10 carrier-grade NAT shared space. Cloud metadata
        // endpoints live here, e.g. Alibaba's 100.100.100.200.
        || (first == 100 && (64..=127).contains(&second))
        // 198.18.0.0/15 benchmarking space: never a real delivery target.
        || (first == 198 && (18..=19).contains(&second))
        // AWS / GCP / Azure cloud-metadata endpoint
        || v4 == Ipv4Addr::new(169, 254, 169, 254)
}

/// The IPv4 address that an IPv6 transition form stands for, when its prefix
/// defines one unambiguously.
fn embedded_ipv4(v6: Ipv6Addr) -> Option<Ipv4Addr> {
    if let Some(v4) = v6.to_ipv4_mapped() {
        return Some(v4);
    }
    let segments = v6.segments();
    if segments[..6] == [0x0064, 0xff9b, 0, 0, 0, 0] {
        // NAT64 well-known prefix 64:ff9b::/96 (RFC 6052). RFC 6052 forbids
        // representing non-global IPv4 addresses here, which the embedded
        // classification below enforces.
        return Some(ipv4_from_segments(segments[6], segments[7]));
    }
    if segments[0] == 0x2002 {
        // 6to4 2002::/16 (RFC 3056): bits 16..48 are the IPv4 address.
        return Some(ipv4_from_segments(segments[1], segments[2]));
    }
    if segments[..6] == [0; 6] {
        // IPv4-compatible ::/96, deprecated by RFC 4291: where a stack still
        // honours it, the destination is the embedded IPv4.
        return Some(ipv4_from_segments(segments[6], segments[7]));
    }
    None
}

fn is_nat64_local_use(v6: Ipv6Addr) -> bool {
    // RFC 8215 local-use NAT64 prefix 64:ff9b:1::/48.
    v6.segments()[..3] == [0x0064, 0xff9b, 0x0001]
}

fn ipv4_from_segments(high: u16, low: u16) -> Ipv4Addr {
    let [a, b] = high.to_be_bytes();
    let [c, d] = low.to_be_bytes();
    Ipv4Addr::new(a, b, c, d)
}

/// The cloud instance-metadata endpoints: the IPv4 link-local address
/// (`169.254.169.254`, shared by AWS/GCP/Azure), Alibaba's
/// `100.100.100.200` in carrier-grade NAT space, and AWS's IPv6 IMDS address
/// (`fd00:ec2::254`).
///
/// Every IPv6 form carrying an embedded IPv4 address is unwrapped with the same
/// decoding as [`is_private_or_internal_ip`], so an IPv4-mapped, NAT64,
/// 6to4 or IPv4-compatible metadata address is detected too.
///
/// Stays blocked even for operator-trusted monitoring sources: no legitimate
/// monitoring backend lives there, and it is the classic SSRF target for
/// stealing instance credentials. A per-source private-address bypass
/// (provenance-gated to admin-created sources) must never re-open it.
pub fn is_cloud_metadata_ip(addr: IpAddr) -> bool {
    let metadata_v4 = Ipv4Addr::new(169, 254, 169, 254);
    let metadata_v4_alibaba = Ipv4Addr::new(100, 100, 100, 200);
    // AWS IPv6 Instance Metadata Service endpoint (fd00:ec2::254).
    let metadata_v6_aws = Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254);
    let is_metadata_v4 = |v4: Ipv4Addr| v4 == metadata_v4 || v4 == metadata_v4_alibaba;
    match addr {
        IpAddr::V4(v4) => is_metadata_v4(v4),
        IpAddr::V6(v6) => v6 == metadata_v6_aws || embedded_ipv4(v6).is_some_and(is_metadata_v4),
    }
}

/// Resolve `target_url` via DNS, verify that every resolved address is public,
/// and return `(host, pinned_addrs)` for use with
/// `reqwest::ClientBuilder::resolve_to_addrs`.
///
/// Pinning the addresses prevents DNS rebinding: the same IPs that passed the
/// SSRF check are the ones the HTTP client will connect to.
pub async fn check_ssrf_and_pin(target_url: &str) -> Result<(String, Vec<SocketAddr>), AppError> {
    let parsed = url::Url::parse(target_url).map_err(|_| {
        AppError::Validation(format!("target_url is not a valid URL: {target_url}"))
    })?;

    let host = parsed
        .host_str()
        .ok_or_else(|| AppError::Validation("target_url has no host".to_string()))?
        .to_owned();

    let port = parsed.port_or_known_default().unwrap_or(80);
    let lookup_addr = format!("{host}:{port}");

    let addrs: Vec<SocketAddr> = tokio::net::lookup_host(&lookup_addr)
        .await
        .map_err(|e| AppError::Validation(format!("target_url DNS resolution failed: {e}")))?
        .collect();

    if addrs.is_empty() {
        return Err(AppError::Validation(
            "target_url DNS resolution returned no addresses".to_string(),
        ));
    }

    reject_internal_resolved_addrs(&addrs)?;

    Ok((host, addrs))
}

fn reject_internal_resolved_addrs(addrs: &[SocketAddr]) -> Result<(), AppError> {
    for socket_addr in addrs {
        if is_private_or_internal_ip(socket_addr.ip()) {
            return Err(AppError::Validation(
                "target_url resolves to private/internal address; request blocked to prevent SSRF"
                    .to_string(),
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn private_ip_detection_rejects_ipv4_mapped_internal_ipv6() {
        for v4 in [
            Ipv4Addr::new(127, 0, 0, 1),
            Ipv4Addr::new(10, 0, 0, 1),
            Ipv4Addr::new(169, 254, 169, 254),
        ] {
            assert!(is_private_or_internal_ip(IpAddr::V6(v4.to_ipv6_mapped())));
        }
    }

    #[test]
    fn private_ip_detection_allows_ipv4_mapped_public_ipv6() {
        assert!(!is_private_or_internal_ip(IpAddr::V6(
            Ipv4Addr::new(8, 8, 8, 8).to_ipv6_mapped()
        )));
    }

    #[test]
    fn private_ip_detection_rejects_loopback_private_and_link_local_ipv4() {
        for raw in [
            [127, 0, 0, 1],
            [10, 1, 2, 3],
            [172, 16, 0, 1],
            [192, 168, 1, 1],
            [169, 254, 1, 1],
        ] {
            assert!(
                is_private_or_internal_ip(IpAddr::V4(Ipv4Addr::from(raw))),
                "{raw:?} must be blocked"
            );
        }
    }

    #[tokio::test]
    async fn check_ssrf_and_pin_rejects_loopback_literal() {
        // A numeric host needs no external DNS query; the guard rejects it
        // before any client is built.
        let error = check_ssrf_and_pin("http://127.0.0.1:8428/metrics")
            .await
            .expect_err("loopback target must be rejected");
        assert!(error.to_string().contains("private/internal"));
    }

    #[test]
    fn private_ip_detection_rejects_special_purpose_ipv4_ranges() {
        for raw in [
            // 0.0.0.0/8 "this network"
            [0, 1, 2, 3],
            // 100.64.0.0/10 boundaries and the Alibaba metadata endpoint
            [100, 64, 0, 1],
            [100, 100, 100, 200],
            [100, 127, 255, 255],
            // 198.18.0.0/15 benchmarking boundaries
            [198, 18, 0, 1],
            [198, 19, 255, 254],
        ] {
            assert!(
                is_private_or_internal_ip(IpAddr::V4(Ipv4Addr::from(raw))),
                "{raw:?} must be blocked"
            );
        }
    }

    #[test]
    fn private_ip_detection_rejects_special_ranges_via_ipv4_mapped_ipv6() {
        for raw in [[0, 1, 2, 3], [100, 100, 100, 200], [198, 18, 0, 1]] {
            assert!(is_private_or_internal_ip(IpAddr::V6(
                Ipv4Addr::from(raw).to_ipv6_mapped()
            )));
        }
    }

    /// The three transition prefixes the classifier decodes, each carrying
    /// `v4`: NAT64 `64:ff9b::/96`, 6to4 `2002::/16` and IPv4-compatible
    /// `::/96`.
    fn transition_forms(v4: Ipv4Addr) -> [Ipv6Addr; 3] {
        let [a, b, c, d] = v4.octets();
        let high = u16::from_be_bytes([a, b]);
        let low = u16::from_be_bytes([c, d]);
        [
            Ipv6Addr::new(0x0064, 0xff9b, 0, 0, 0, 0, high, low),
            Ipv6Addr::new(0x2002, high, low, 0, 0, 0, 0, 0),
            Ipv6Addr::new(0, 0, 0, 0, 0, 0, high, low),
        ]
    }

    #[test]
    fn private_ip_detection_rejects_internal_ipv4_embedded_in_transition_prefixes() {
        for v4 in [
            Ipv4Addr::new(127, 0, 0, 1),
            Ipv4Addr::new(10, 1, 2, 3),
            Ipv4Addr::new(169, 254, 169, 254),
            Ipv4Addr::new(100, 100, 100, 200),
            Ipv4Addr::new(198, 18, 0, 1),
            Ipv4Addr::new(0, 0, 0, 1),
        ] {
            for v6 in transition_forms(v4) {
                assert!(
                    is_private_or_internal_ip(IpAddr::V6(v6)),
                    "{v6} embeds {v4} and must be blocked"
                );
            }
        }
    }

    #[test]
    fn private_ip_detection_allows_public_ipv4_embedded_in_transition_prefixes() {
        for v4 in [
            Ipv4Addr::new(8, 8, 8, 8),
            Ipv4Addr::new(1, 1, 1, 1),
            Ipv4Addr::new(100, 128, 0, 1),
        ] {
            for v6 in transition_forms(v4) {
                assert!(
                    !is_private_or_internal_ip(IpAddr::V6(v6)),
                    "{v6} embeds public {v4} and must stay reachable"
                );
            }
        }
    }

    #[test]
    fn private_ip_detection_refuses_local_use_nat64_prefix() {
        for v6 in [
            // 64:ff9b:1::/48 with a public, a private and a zero embedded tail.
            Ipv6Addr::new(0x0064, 0xff9b, 0x0001, 0, 0, 0, 0x0808, 0x0808),
            Ipv6Addr::new(0x0064, 0xff9b, 0x0001, 0, 0, 0, 0x0a00, 0x0001),
            Ipv6Addr::new(0x0064, 0xff9b, 0x0001, 0, 0, 0, 0, 0),
        ] {
            assert!(
                is_private_or_internal_ip(IpAddr::V6(v6)),
                "{v6} is inside the ambiguous local-use NAT64 block"
            );
        }
    }

    #[test]
    fn private_ip_detection_allows_ordinary_public_addresses() {
        for v6 in [
            Ipv6Addr::new(0x2606, 0x4700, 0, 0, 0, 0, 0, 0x1111),
            Ipv6Addr::new(0x2001, 0x4860, 0x4860, 0, 0, 0, 0, 0x8888),
        ] {
            assert!(!is_private_or_internal_ip(IpAddr::V6(v6)), "{v6}");
        }
    }

    #[test]
    fn private_ip_detection_allows_public_neighbours_of_special_ranges() {
        for raw in [
            [100, 128, 0, 1],
            [198, 17, 255, 255],
            [198, 20, 0, 1],
            [1, 1, 1, 1],
        ] {
            assert!(
                !is_private_or_internal_ip(IpAddr::V4(Ipv4Addr::from(raw))),
                "{raw:?} must stay reachable"
            );
        }
    }

    #[test]
    fn cloud_metadata_ip_is_detected_via_v4_ipv4_mapped_v6_and_aws_ipv6() {
        let metadata = Ipv4Addr::new(169, 254, 169, 254);
        assert!(is_cloud_metadata_ip(IpAddr::V4(metadata)));
        assert!(is_cloud_metadata_ip(IpAddr::V6(metadata.to_ipv6_mapped())));
        // Alibaba metadata endpoint inside carrier-grade NAT space.
        let alibaba = Ipv4Addr::new(100, 100, 100, 200);
        assert!(is_cloud_metadata_ip(IpAddr::V4(alibaba)));
        assert!(is_cloud_metadata_ip(IpAddr::V6(alibaba.to_ipv6_mapped())));
        // AWS IPv6 IMDS endpoint (fd00:ec2::254).
        assert!(is_cloud_metadata_ip(IpAddr::V6(std::net::Ipv6Addr::new(
            0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254
        ))));
        // A different link-local / unique-local address is not the metadata endpoint.
        assert!(!is_cloud_metadata_ip(IpAddr::V4(Ipv4Addr::new(
            169, 254, 1, 1
        ))));
        // Another carrier-grade NAT address is private but not a metadata endpoint.
        assert!(!is_cloud_metadata_ip(IpAddr::V4(Ipv4Addr::new(
            100, 64, 0, 1
        ))));
        assert!(!is_cloud_metadata_ip(IpAddr::V4(Ipv4Addr::new(
            10, 0, 0, 5
        ))));
        assert!(!is_cloud_metadata_ip(IpAddr::V6(std::net::Ipv6Addr::new(
            0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0001
        ))));
    }

    #[test]
    fn cloud_metadata_ip_is_detected_through_transition_prefixes() {
        for v4 in [
            Ipv4Addr::new(169, 254, 169, 254),
            Ipv4Addr::new(100, 100, 100, 200),
        ] {
            for v6 in transition_forms(v4) {
                assert!(
                    is_cloud_metadata_ip(IpAddr::V6(v6)),
                    "{v6} wraps the metadata endpoint {v4}"
                );
            }
        }
        for v4 in [Ipv4Addr::new(8, 8, 8, 8), Ipv4Addr::new(169, 254, 1, 1)] {
            for v6 in transition_forms(v4) {
                assert!(
                    !is_cloud_metadata_ip(IpAddr::V6(v6)),
                    "{v6} wraps {v4}, which is not a metadata endpoint"
                );
            }
        }
    }

    #[test]
    fn resolved_hostname_rejects_ipv4_mapped_internal_address() {
        let addrs = [SocketAddr::new(
            IpAddr::V6(Ipv4Addr::new(127, 0, 0, 1).to_ipv6_mapped()),
            8428,
        )];

        assert!(matches!(
            reject_internal_resolved_addrs(&addrs),
            Err(AppError::Validation(_))
        ));
    }

    #[test]
    fn resolved_hostname_rejects_nat64_internal_address() {
        let addrs = [SocketAddr::new(
            IpAddr::V6(Ipv6Addr::new(0x0064, 0xff9b, 0, 0, 0, 0, 0x7f00, 0x0001)),
            8428,
        )];

        assert!(matches!(
            reject_internal_resolved_addrs(&addrs),
            Err(AppError::Validation(_))
        ));
    }

    #[tokio::test]
    async fn check_ssrf_and_pin_rejects_nat64_metadata_literal() {
        // An IPv6 literal resolves without DNS, so the guard alone decides.
        let error = check_ssrf_and_pin("http://[64:ff9b::a9fe:a9fe]/latest/meta-data/")
            .await
            .expect_err("NAT64 metadata target must be rejected");
        assert!(error.to_string().contains("private/internal"));
    }
}
