//! The address rule as a written specification: which addresses `web_fetch` must refuse,
//! as blocks from the IANA special-purpose address registries (IPv4 and IPv6), plus the
//! IPv6 forms that carry an IPv4 address and are judged by it. Kept apart from the
//! implementation (`websearch::is_public_ip`) on purpose: the Kani proof in this module
//! shows the two agree on every IPv4 and IPv6 address; unit tests sample it without Kani.

/// IPv4 blocks that are not globally reachable (address, prefix length).
const V4_REFUSED: [(u32, u32); 15] = [
    (0x0000_0000, 8),  // 0.0.0.0/8 "this network"
    (0x0A00_0000, 8),  // 10.0.0.0/8 private
    (0x6440_0000, 10), // 100.64.0.0/10 shared (CGN)
    (0x7F00_0000, 8),  // 127.0.0.0/8 loopback
    (0xA9FE_0000, 16), // 169.254.0.0/16 link-local
    (0xAC10_0000, 12), // 172.16.0.0/12 private
    (0xC000_0000, 24), // 192.0.0.0/24 IETF protocol assignments
    (0xC000_0200, 24), // 192.0.2.0/24 documentation
    (0xC058_6300, 24), // 192.88.99.0/24 6to4 relay anycast (deprecated)
    (0xC0A8_0000, 16), // 192.168.0.0/16 private
    (0xC612_0000, 15), // 198.18.0.0/15 benchmarking
    (0xC633_6400, 24), // 198.51.100.0/24 documentation
    (0xCB00_7100, 24), // 203.0.113.0/24 documentation
    (0xE000_0000, 4),  // 224.0.0.0/4 multicast
    (0xF000_0000, 4),  // 240.0.0.0/4 reserved, incl. 255.255.255.255
];

/// IPv6 blocks refused outright (address, prefix length).
const V6_REFUSED: [(u128, u32); 11] = [
    (0, 96),                      // ::/96 unspecified, loopback, IPv4-compatible
    (0x0064_ff9b_0001 << 80, 48), // 64:ff9b:1::/48 local-use NAT64
    (0x0100 << 112, 64),          // 100::/64 discard
    (0x2001 << 112, 32),          // 2001::/32 Teredo (carries an obfuscated IPv4)
    (0x2001_0db8 << 96, 32),      // 2001:db8::/32 documentation
    (0x3fff << 112, 20),          // 3fff::/20 documentation
    (0x5f00 << 112, 16),          // 5f00::/16 SRv6 SIDs
    (0xfc00 << 112, 7),           // fc00::/7 unique local
    (0xfe80 << 112, 10),          // fe80::/10 link-local
    (0xfec0 << 112, 10),          // fec0::/10 site-local (deprecated)
    (0xff00 << 112, 8),           // ff00::/8 multicast
];

fn in_block(addr: u128, base: u128, len: u32, width: u32) -> bool {
    let shift = width - len;
    (addr >> shift) == (base >> shift)
}

/// The specification: may `web_fetch` connect to `ip`?
pub(super) fn spec_allows(ip: &std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v) => {
            let a = u128::from(u32::from(*v));
            !V4_REFUSED
                .iter()
                .any(|&(b, l)| in_block(a, u128::from(b), l, 32))
        }
        std::net::IpAddr::V6(v) => {
            let a = u128::from(*v);
            let embedded = |shift: u32| {
                let v4 = std::net::Ipv4Addr::from((a >> shift) as u32);
                spec_allows(&std::net::IpAddr::V4(v4))
            };
            if in_block(a, 0xffff << 32, 96, 128) {
                return embedded(0); // ::ffff:a.b.c.d IPv4-mapped
            }
            if in_block(a, 0x0064_ff9b << 96, 96, 128) {
                return embedded(0); // 64:ff9b::a.b.c.d NAT64 well-known prefix
            }
            if in_block(a, 0x2002 << 112, 16, 128) {
                return embedded(80); // 2002:aabb:ccdd::/48 6to4
            }
            !V6_REFUSED.iter().any(|&(b, l)| in_block(a, b, l, 128))
        }
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    #[kani::proof]
    fn every_ipv4_address_is_judged_as_specified() {
        let ip = IpAddr::V4(Ipv4Addr::from(kani::any::<u32>()));
        assert_eq!(super::super::websearch::is_public_ip(&ip), spec_allows(&ip));
    }

    #[kani::proof]
    fn every_ipv6_address_is_judged_as_specified() {
        let ip = IpAddr::V6(Ipv6Addr::from(kani::any::<u128>()));
        assert_eq!(super::super::websearch::is_public_ip(&ip), spec_allows(&ip));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sampled without Kani: every refused block's first and last address, and one address
    /// just outside it; the mapped, NAT64 and 6to4 forms of a private and a public address.
    #[test]
    fn spec_and_implementation_agree_on_block_edges() {
        let mut probes: Vec<std::net::IpAddr> = Vec::new();
        for &(b, l) in &V4_REFUSED {
            let last = b | (u32::MAX >> l);
            for a in [b, last, b.wrapping_sub(1), last.wrapping_add(1)] {
                probes.push(std::net::Ipv4Addr::from(a).into());
            }
        }
        for &(b, l) in &V6_REFUSED {
            let last = b | (u128::MAX >> l);
            for a in [b, last, b.wrapping_sub(1), last.wrapping_add(1)] {
                probes.push(std::net::Ipv6Addr::from(a).into());
            }
        }
        for s in [
            "::ffff:10.0.0.1",
            "::ffff:8.8.8.8",
            "64:ff9b::10.0.0.1",
            "64:ff9b::8.8.8.8",
            "2002:0a00:0001::1",
            "2002:0808:0808::1",
            "2001:4860::8888",
            "1.1.1.1",
        ] {
            probes.push(s.parse().unwrap());
        }
        let wrong: Vec<String> = probes
            .iter()
            .filter(|ip| super::super::websearch::is_public_ip(ip) != spec_allows(ip))
            .map(|ip| {
                format!(
                    "{ip}: code {} spec {}",
                    super::super::websearch::is_public_ip(ip),
                    spec_allows(ip)
                )
            })
            .collect();
        assert!(
            wrong.is_empty(),
            "{} of {} disagree:\n{}",
            wrong.len(),
            probes.len(),
            wrong.join("\n")
        );
    }
}
