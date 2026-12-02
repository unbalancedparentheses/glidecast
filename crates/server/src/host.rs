//! What the client may need of this machine when it isn't running: its Ethernet address,
//! to wake it (Wake-on-LAN). The interface of the default IPv4 route (/proc/net/route), its
//! address from /sys/class/net; zeros if there is none (a tunnel, no route).

pub fn lan_mac() -> [u8; 6] {
    let route = std::fs::read_to_string("/proc/net/route").unwrap_or_default();
    default_iface(&route)
        .and_then(|i| std::fs::read_to_string(format!("/sys/class/net/{i}/address")).ok())
        .and_then(|a| parse_mac(&a))
        .unwrap_or([0; 6])
}

/// The interface of the default route (destination 0, mask 0).
fn default_iface(route: &str) -> Option<&str> {
    route.lines().skip(1).find_map(|l| {
        let f: Vec<&str> = l.split_whitespace().collect();
        (f.len() > 7 && f[1] == "00000000" && f[7] == "00000000").then_some(f[0])
    })
}

pub fn parse_mac(s: &str) -> Option<[u8; 6]> {
    let b: Vec<u8> = s
        .trim()
        .split(':')
        .map(|h| u8::from_str_radix(h, 16).ok())
        .collect::<Option<_>>()?;
    let m: [u8; 6] = b.try_into().ok()?;
    (m != [0; 6]).then_some(m)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_route_and_mac() {
        let route = "Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\n\
                     tailscale0\t00406440\t00000000\t0001\t0\t0\t0\t00C0FFFF\n\
                     enp5s0\t00000000\t0101A8C0\t0003\t0\t0\t100\t00000000\n";
        assert_eq!(default_iface(route), Some("enp5s0"));
        assert_eq!(
            parse_mac("a8:a1:59:12:34:ff\n"),
            Some([0xa8, 0xa1, 0x59, 0x12, 0x34, 0xff])
        );
        assert_eq!(parse_mac("00:00:00:00:00:00"), None);
        assert_eq!(parse_mac("garbage"), None);
    }
}
