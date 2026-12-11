use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct VideoCapabilityCatalog {
    pub schema_version: String,
    pub providers: Vec<ProviderCapability>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct ProviderCapability {
    pub provider: String,
    pub verified: bool,
    pub supported_models: Vec<String>,
    pub supported_operations: Vec<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct ArtifactDescriptor {
    pub kind: String,
    pub download_url: String,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct VideoTaskStatusResponse {
    pub schema_version: String,
    pub provider: String,
    pub provider_task_id: String,
    pub provider_status: String,
    pub artifact_available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifact_url_expires_at: Option<u64>,
    pub media_validated: bool,
    pub reconciliation_capability: String,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub artifacts: Vec<ArtifactDescriptor>,
}

pub fn validate_secure_url(url_str: &str) -> bool {
    let trimmed = url_str.trim();
    if trimmed.is_empty()
        || trimmed.contains('\\')
        || trimmed.bytes().any(|b| b.is_ascii_control() || b == b' ')
    {
        return false;
    }
    let Some(host_trimmed) = secure_url_host(trimmed) else {
        return false;
    };

    if let Ok(ip) = host_trimmed.parse::<IpAddr>() {
        return is_public_ip(ip);
    }

    is_valid_public_hostname(&host_trimmed)
}

fn validate_optional_port(port_str: &str) -> bool {
    if port_str.is_empty() {
        return false;
    }
    port_str.parse::<u16>().is_ok_and(|p| p > 0)
}

fn secure_url_host(url_str: &str) -> Option<String> {
    let prefix = url_str.get(..8)?;
    if !prefix.eq_ignore_ascii_case("https://") {
        return None;
    }
    let rest = &url_str[8..];
    if rest.is_empty() {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    if let Some(after_open) = authority.strip_prefix('[') {
        let (v6_raw, tail) = after_open.split_once(']')?;
        if !tail.is_empty() {
            let port_str = tail.strip_prefix(':')?;
            if !validate_optional_port(port_str) {
                return None;
            }
        }
        let parsed_v6 = v6_raw.parse::<Ipv6Addr>().ok()?;
        return Some(parsed_v6.to_string());
    }
    if authority.contains(']') {
        return None;
    }
    let host = match authority.split_once(':') {
        Some((h, port_str)) => {
            if port_str.contains(':') || !validate_optional_port(port_str) {
                return None;
            }
            h
        }
        None => authority,
    };
    let normalized = host.to_ascii_lowercase();
    let trimmed = normalized.trim_end_matches('.');
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn is_valid_public_hostname(host: &str) -> bool {
    if host.is_empty()
        || host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".internal")
        || host.ends_with(".local")
        || host.ends_with(".localdomain")
        || !host.contains('.')
    {
        return false;
    }
    for label in host.split('.') {
        if label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return false;
        }
    }
    // If the final TLD label is all digits or hex (0x...), treat it as a numeric IPv4 form.
    !host.rsplit('.').next().is_some_and(|tld| {
        tld.bytes().all(|b| b.is_ascii_digit())
            || tld
                .strip_prefix("0x")
                .is_some_and(|hex| !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit()))
    })
}

fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_public_ipv4(ip),
        IpAddr::V6(ip) => is_public_ipv6(ip),
    }
}

fn is_public_ipv4(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    let is_cgnat = octets[0] == 100 && (64..=127).contains(&octets[1]);
    let is_this_net = octets[0] == 0;
    let is_ietf_protocol = octets[0] == 192 && octets[1] == 0 && octets[2] == 0;
    let is_benchmark = octets[0] == 198 && (octets[1] == 18 || octets[1] == 19);
    let is_doc = (octets[0] == 192 && octets[1] == 0 && octets[2] == 2)
        || (octets[0] == 198 && octets[1] == 51 && octets[2] == 100)
        || (octets[0] == 203 && octets[1] == 0 && octets[2] == 113);
    let is_reserved = octets[0] >= 240;

    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || is_cgnat
        || is_this_net
        || is_ietf_protocol
        || is_benchmark
        || is_doc
        || is_reserved)
}

fn is_public_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(mapped_v4) = ip.to_ipv4_mapped() {
        return is_public_ipv4(mapped_v4);
    }
    let segs = ip.segments();
    // Deprecated IPv4-compatible IPv6 (`::w.x.y.z`, excluding `::` and `::1` handled below)
    if segs[0..6] == [0, 0, 0, 0, 0, 0] && (segs[6] != 0 || segs[7] > 1) {
        let compat_v4 = Ipv4Addr::new(
            (segs[6] >> 8) as u8,
            segs[6] as u8,
            (segs[7] >> 8) as u8,
            segs[7] as u8,
        );
        return is_public_ipv4(compat_v4);
    }
    let first = segs[0];
    let is_unique_local = first & 0xfe00 == 0xfc00;
    let is_link_local = first & 0xffc0 == 0xfe80;
    let is_doc = first == 0x2001 && segs[1] == 0x0db8;
    let is_benchmark = first == 0x2001 && segs[1] == 0x0002 && segs[2] == 0;
    let is_discard = first == 0x0100 && segs[1..4] == [0, 0, 0];

    !(ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || is_unique_local
        || is_link_local
        || is_doc
        || is_benchmark
        || is_discard)
}

#[cfg(test)]
mod tests {
    use super::validate_secure_url;

    #[test]
    fn blocks_ssrf_query_fragment_userinfo_ipv6_mapped_and_shorthand_ips() {
        assert!(!validate_secure_url("https://127.0.0.1?bypass=1"));
        assert!(!validate_secure_url("https://localhost#bypass"));
        assert!(!validate_secure_url("https://169.254.169.254?latest"));
        assert!(!validate_secure_url("https://sub.localhost/frame.png"));
        assert!(!validate_secure_url(
            "https://cdn.example.com@127.0.0.1/a.png"
        ));
        assert!(!validate_secure_url("https://[::ffff:127.0.0.1]/a.png"));
        assert!(!validate_secure_url(
            "https://[::ffff:169.254.169.254]/a.png"
        ));
        assert!(!validate_secure_url("https://[127.0.0.1]/a.png"));
        assert!(!validate_secure_url("https://[::1/a.png"));
        assert!(!validate_secure_url("https://100.64.0.1/a.png"));
        assert!(!validate_secure_url("https://0.1.2.3/a.png"));
        assert!(!validate_secure_url("https://127.1/a.png"));
        assert!(!validate_secure_url("https://127.0.0.0x1/a.png"));
        assert!(!validate_secure_url("https://2130706433/a.png"));
        assert!(!validate_secure_url("https:/é/a.png"));
        assert!(validate_secure_url("https://cdn.example.com/frame.png"));
        assert!(validate_secure_url(
            "https://cdn.example.com:8443/frame.png?token=1"
        ));
        assert!(validate_secure_url(
            "https://[2606:4700:4700::1111]/frame.png"
        ));
    }
}
