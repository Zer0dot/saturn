//! Guest network configuration, per userspace backend.
//!
//! Adding any `krun_add_net_*` device disables libkrun's TSI backend, so the
//! guest gets its own network namespace where `127.0.0.1` stays guest-internal
//! (closing the TSI host-loopback leak). The host-side userspace backend differs
//! by platform: passt on Linux (unixstream fd), gvproxy on macOS (unixgram
//! vfkit socket). Each backend pins its own fixed guest link. The guest kernel
//! comes up with the interface down and no route, and the tenant rootfs ships no
//! `ip`/`dhcp` client — but it does ship `python3`. A small python preamble
//! (delivered over the boot share, run before the entrypoint exec) brings `eth0`
//! up with the static address and default route via raw ioctls + netlink.

use crate::runtime::PortMap;

/// One backend's fixed guest link plus the resolvers seeded into the guest.
pub struct Backend {
    pub guest_addr: &'static str,
    pub gateway_addr: &'static str,
    pub netmask: &'static str,
    /// Guest `/etc/resolv.conf` nameservers, in order.
    pub nameservers: &'static [&'static str],
}

/// passt link, mirroring its `-a/-g/-n`. Not derived from the host network — a
/// deterministic private /24 the host never routes. Public resolvers: passt NATs
/// the guest's outbound egress, so any resolver reachable from the host works.
pub const PASST: Backend = Backend {
    guest_addr: "172.16.0.2",
    gateway_addr: "172.16.0.1",
    netmask: "255.255.255.0",
    nameservers: &["1.1.1.1", "8.8.8.8"],
};

/// gvproxy's default subnet (192.168.127.0/24): gateway first usable, guest
/// second. The gateway runs gvproxy's built-in DNS forwarder; public resolvers
/// follow as fallbacks since outbound egress is NAT-dialed the same way.
pub const GVPROXY: Backend = Backend {
    guest_addr: "192.168.127.2",
    gateway_addr: "192.168.127.1",
    netmask: "255.255.255.0",
    nameservers: &["192.168.127.1", "1.1.1.1", "8.8.8.8"],
};

/// passt's `-n` (prefix length) — must match [`PASST`]'s netmask. Consumed only
/// by the libkrun boot path (via `passt_args`).
#[cfg_attr(not(feature = "libkrun"), allow(dead_code))]
pub const PREFIX_LEN: &str = "24";

/// The guest MAC for the virtio-net device (locally-administered, unicast).
#[cfg_attr(not(feature = "libkrun"), allow(dead_code))]
pub const GUEST_MAC: [u8; 6] = [0x5a, 0x94, 0x00, 0x00, 0x00, 0x01];

/// virtio-net feature bits the userspace backends activate (`COMPAT_NET_FEATURES`
/// in libkrun.h: CSUM | GUEST_CSUM | GUEST_TSO4 | GUEST_UFO | HOST_TSO4 |
/// HOST_UFO). The fd-variant of `krun_add_net_unixstream` fails device activation
/// (a vcpu `BadActivate` panic) with `features == 0`; these bits are what makes
/// it stick.
#[cfg_attr(not(feature = "libkrun"), allow(dead_code))]
pub const COMPAT_NET_FEATURES: u32 = 0x4c83;

/// libkrun's `NET_FLAG_VFKIT`: with a unixgram socket path, send the vfkit magic
/// on connect — required for gvproxy's `-listen-vfkit` endpoint.
#[cfg_attr(not(feature = "libkrun"), allow(dead_code))]
pub const NET_FLAG_VFKIT: u32 = 1 << 0;

/// Basename of the guest netcfg script staged on the boot share alongside the env
/// file; the init preamble runs it before unmounting the share.
pub const SCRIPT_NAME: &str = "netcfg.py";

/// The guest netcfg script: set the backend's guest address on `eth0`, bring it
/// up, and add a default route via the backend gateway, using only python3 stdlib
/// (the rootfs has no `ip`/`ifconfig`/dhcp client). Best-effort — any failure
/// leaves the guest without egress but must not wedge boot, so the init line runs
/// it non-fatally.
pub fn guest_script(backend: &Backend) -> String {
    let guest_addr = backend.guest_addr;
    let gateway_addr = backend.gateway_addr;
    let netmask = backend.netmask;
    format!(
        "import socket as k,struct,fcntl,os\n\
         I=b'eth0';s=k.socket(k.AF_INET,k.SOCK_DGRAM)\n\
         def r(o,a):fcntl.ioctl(s,o,struct.pack('16sH2s4s8s',I,2,b'\\0\\0',k.inet_aton(a),b'\\0'*8))\n\
         r(0x8916,'{guest_addr}');r(0x891C,'{netmask}')\n\
         f=struct.unpack('16sH',fcntl.ioctl(s,0x8913,struct.pack('16sH',I,0))[:18])[1]\n\
         fcntl.ioctl(s,0x8914,struct.pack('16sH',I,f|1))\n\
         x=k.if_nametoindex('eth0');n=k.socket(k.AF_NETLINK,k.SOCK_RAW,0);n.bind((0,0))\n\
         def a(t,d):l=4+len(d);return struct.pack('HH',l,t)+d+b'\\0'*((4-l%4)%4)\n\
         m=struct.pack('BBBBBBBBI',2,0,0,0,254,3,0,1,0)+a(1,k.inet_aton('0.0.0.0'))+a(5,k.inet_aton('{gateway_addr}'))+a(4,struct.pack('I',x))\n\
         n.send(struct.pack('IHHII',16+len(m),24,1|0x400|4,1,os.getpid())+m)\n"
    )
}

/// The init-script fragment seeding the backend's resolvers into the guest's
/// `/etc/resolv.conf` (the image ships no resolver).
pub fn resolv_conf_cmd(backend: &Backend) -> String {
    let lines: String = backend
        .nameservers
        .iter()
        .map(|n| format!("nameserver {n}\\n"))
        .collect();
    format!("printf '{lines}' > /etc/resolv.conf; ")
}

/// passt argv (after the binary path) for one boot: foreground, its control
/// socket at `sock`, the fixed guest link, and a host->guest TCP forward for
/// each entry in `forwards`. passt runs its own DHCP/NDP + NAT; the host->guest
/// forward replaces `krun_set_port_map`, which returns `-ENOTSUP` once a net
/// device disables TSI.
///
/// `--map-host-loopback none` / `--map-guest-addr none` disable passt's default
/// guest->host redirections: without them the guest reaches the host's loopback
/// (via the gateway address) and global services, reopening the TSI leak this
/// device exists to close. Each `-t` forward is qualified with its `bind`
/// address so it's reachable only from there — except an unspecified
/// (`0.0.0.0`) bind, which passt only accepts as an address-less spec.
#[cfg_attr(not(feature = "libkrun"), allow(dead_code))]
pub fn passt_args(sock: &str, forwards: &[PortMap]) -> Vec<String> {
    let mut args = vec![
        "-f".to_string(),
        "-s".to_string(),
        sock.to_string(),
        "-a".to_string(),
        PASST.guest_addr.to_string(),
        "-n".to_string(),
        PREFIX_LEN.to_string(),
        "-g".to_string(),
        PASST.gateway_addr.to_string(),
        "--map-host-loopback".to_string(),
        "none".to_string(),
        "--map-guest-addr".to_string(),
        "none".to_string(),
    ];
    // A lost VMM must release the forwarded port, even without `down`.
    args.push("--one-off".into());
    // Two specs on the same host port (e.g. loopback + a 127.0.0.0/8 bind) only
    // warn-and-bind-both on passt >= 2025_09 (the pinned build); older passt
    // rejects the second spec outright.
    for m in forwards {
        args.push("-t".to_string());
        args.push(if m.bind.is_unspecified() {
            format!("{}:{}", m.host, m.guest)
        } else {
            format!("{}/{}:{}", m.bind, m.host, m.guest)
        });
    }
    args
}

/// gvproxy argv (after the binary path) for one boot: the host-access-suppressing
/// config file, the unixgram vfkit socket libkrun's net device attaches to, and
/// the control API socket the port forward is exposed through.
#[cfg_attr(not(feature = "libkrun"), allow(dead_code))]
pub fn gvproxy_args(vfkit_sock: &str, api_sock: &str, config_file: &str) -> Vec<String> {
    vec![
        "-config".to_string(),
        config_file.to_string(),
        "-listen-vfkit".to_string(),
        format!("unixgram://{vfkit_sock}"),
        "-listen".to_string(),
        format!("unix://{api_sock}"),
    ]
}

/// gvproxy config file disabling its guest->host conveniences.
///
/// gvproxy has no CLI flag for this: its default mode NATs the subnet's host
/// address (192.168.127.254) to the HOST loopback and publishes it in DNS as
/// host.containers.internal — the exact leak the net device exists to close.
/// Config-file mode skips the DNS records and ssh forward, and a non-empty
/// `nat`/`gatewayVirtualIPs` suppresses both host-address defaults. The entries
/// reference only 192.0.2.1 (TEST-NET-1, never routed): the gateway then never
/// answers for the host address and no address maps to the host loopback.
#[cfg_attr(not(feature = "libkrun"), allow(dead_code))]
pub fn gvproxy_config_yaml() -> String {
    format!(
        "stack:\n\
        \x20 subnet: {subnet}\n\
        \x20 gatewayIP: {gateway}\n\
        \x20 nat:\n\
        \x20   192.0.2.1: 192.0.2.1\n\
        \x20 gatewayVirtualIPs:\n\
        \x20   - 192.0.2.1\n",
        subnet = "192.168.127.0/24",
        gateway = GVPROXY.gateway_addr,
    )
}

/// JSON body for gvproxy's `/services/forwarder/expose`: bind the host port at
/// `map.bind`, forward to the guest's fixed address. Replaces both passt `-t`
/// and `krun_set_port_map` (`-ENOTSUP` once a net device is added).
#[cfg_attr(not(feature = "libkrun"), allow(dead_code))]
pub fn gvproxy_expose_body(map: &PortMap) -> String {
    format!(
        "{{\"local\":\"{}:{}\",\"remote\":\"{guest}:{}\"}}",
        map.bind,
        map.host,
        map.guest,
        guest = GVPROXY.guest_addr,
    )
}

/// The full HTTP/1.1 request exposing one forward over gvproxy's API socket.
#[cfg_attr(not(feature = "libkrun"), allow(dead_code))]
pub fn gvproxy_expose_request(map: &PortMap) -> String {
    let body = gvproxy_expose_body(map);
    format!(
        "POST /services/forwarder/expose HTTP/1.1\r\n\
         Host: gvproxy\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n{}",
        body.len(),
        body
    )
}

/// Whether an HTTP response's status line reports 200. Token-matched, not a
/// substring, so a "200" elsewhere can't false-positive.
#[cfg_attr(not(feature = "libkrun"), allow(dead_code))]
pub fn http_response_ok(head: &str) -> bool {
    head.split_whitespace().nth(1) == Some("200")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn map(bind: Ipv4Addr, host: u16, guest: u16) -> PortMap {
        PortMap { bind, host, guest }
    }

    fn loopback_map(host: u16, guest: u16) -> PortMap {
        map(Ipv4Addr::LOCALHOST, host, guest)
    }

    #[test]
    fn passt_args_pin_the_guest_link_and_forward() {
        let args = passt_args("/run/passt.sock", &[loopback_map(8080, 8080)]);
        // Foreground + control socket + fixed link, then the TCP forward.
        assert_eq!(&args[0..3], &["-f", "-s", "/run/passt.sock"]);
        let joined = args.join(" ");
        assert!(joined.contains("-a 172.16.0.2"));
        assert!(joined.contains("-n 24"));
        assert!(joined.contains("-g 172.16.0.1"));
        assert!(joined.contains("-t 127.0.0.1/8080:8080"));
    }

    #[test]
    fn passt_args_disable_guest_to_host_loopback_and_global_mapping() {
        // Without these, the guest reaches host loopback via the gateway addr
        // (172.16.0.1) and the host global addr — the TSI leak the net device
        // is meant to close.
        let args = passt_args("/s", &[loopback_map(8080, 8080)]);
        let joined = args.join(" ");
        assert!(joined.contains("--map-host-loopback none"));
        assert!(joined.contains("--map-guest-addr none"));
    }

    #[test]
    fn passt_forwards_bind_loopback_only() {
        // The default config's forwards are loopback-scoped so the guest is
        // reachable from the host, never the LAN.
        let args = passt_args("/s", &[loopback_map(18090, 8080), loopback_map(9099, 9099)]);
        for (i, a) in args.iter().enumerate() {
            if a == "-t" {
                assert!(
                    args[i + 1].starts_with("127.0.0.1/"),
                    "forward {} not loopback-scoped",
                    args[i + 1]
                );
            }
        }
    }

    #[test]
    fn passt_args_emit_one_forward_per_pair() {
        let args = passt_args("/s", &[loopback_map(18090, 8080), loopback_map(9099, 9099)]);
        let ts = args.iter().filter(|a| a.as_str() == "-t").count();
        assert_eq!(ts, 2, "one -t per host->guest pair");
        assert!(args.iter().any(|a| a == "127.0.0.1/18090:8080"));
        assert!(args.iter().any(|a| a == "127.0.0.1/9099:9099"));
    }

    #[test]
    fn passt_args_with_no_forwards_still_configure_the_link() {
        let args = passt_args("/s", &[]);
        assert!(!args.iter().any(|a| a == "-t"), "no forward => no -t");
        assert!(args.iter().any(|a| a == "-a"));
    }

    #[test]
    fn passt_args_qualify_an_explicit_non_loopback_bind() {
        let args = passt_args("/s", &[map(Ipv4Addr::new(100, 64, 0, 5), 9000, 8080)]);
        assert!(args.iter().any(|a| a == "100.64.0.5/9000:8080"));
    }

    #[test]
    fn passt_args_unspecified_bind_is_an_unqualified_forward() {
        // passt only accepts "all interfaces" as an address-less -t spec.
        let args = passt_args("/s", &[map(Ipv4Addr::UNSPECIFIED, 9000, 8080)]);
        let t = args.iter().position(|a| a == "-t").unwrap();
        assert_eq!(args[t + 1], "9000:8080");
    }

    #[test]
    fn passt_forwards_both_loopback_and_an_explicit_non_loopback_bind() {
        // A non-loopback --bind keeps the loopback forward too (same ports on
        // both), so a later bare command's loopback probe stays correct.
        let args = passt_args(
            "/s",
            &[
                loopback_map(9000, 8080),
                map(Ipv4Addr::new(192, 168, 1, 10), 9000, 8080),
            ],
        );
        assert!(args.iter().any(|a| a == "127.0.0.1/9000:8080"));
        assert!(args.iter().any(|a| a == "192.168.1.10/9000:8080"));
        assert_eq!(args.iter().filter(|a| a.as_str() == "-t").count(), 2);
    }

    #[test]
    fn passt_codex_forward_stays_loopback_when_app_bind_is_unspecified() {
        let args = passt_args(
            "/s",
            &[
                map(Ipv4Addr::UNSPECIFIED, 9000, 8080),
                loopback_map(1455, 1455),
            ],
        );
        assert!(args.iter().any(|a| a == "9000:8080"));
        assert!(args.iter().any(|a| a == "127.0.0.1/1455:1455"));
    }

    #[test]
    fn guest_script_sets_address_gateway_and_brings_up_the_interface() {
        for (backend, guest, gateway) in [
            (&PASST, "172.16.0.2", "172.16.0.1"),
            (&GVPROXY, "192.168.127.2", "192.168.127.1"),
        ] {
            let s = guest_script(backend);
            // The address + gateway must be the backend's pinned link, and the
            // SIOCSIFFLAGS ioctl (0x8914) with IFF_UP must run to bring eth0 up.
            assert!(s.contains(guest));
            assert!(s.contains(gateway));
            assert!(s.contains("0x8914"));
            assert!(s.contains("eth0"));
            // No embedded double-quote: the init script that references it rides
            // the guest kernel cmdline, whose transport splits on unescaped quotes.
            assert!(!s.contains('"'));
        }
    }

    #[test]
    fn compat_net_features_is_the_libkrun_backend_bitset() {
        // CSUM|GUEST_CSUM|GUEST_TSO4|GUEST_UFO|HOST_TSO4|HOST_UFO per libkrun.h.
        let expected = (1 << 0) | (1 << 1) | (1 << 7) | (1 << 10) | (1 << 11) | (1 << 14);
        assert_eq!(COMPAT_NET_FEATURES, expected);
        // NET_FLAG_VFKIT is (1 << 0) in libkrun.h.
        assert_eq!(NET_FLAG_VFKIT, 1);
    }

    #[test]
    fn resolv_cmd_is_byte_identical_for_passt() {
        // The Linux guest boot line must not change across the backend split.
        assert_eq!(
            resolv_conf_cmd(&PASST),
            "printf 'nameserver 1.1.1.1\\nnameserver 8.8.8.8\\n' > /etc/resolv.conf; "
        );
    }

    #[test]
    fn resolv_cmd_for_gvproxy_leads_with_the_gateway_dns() {
        // gvproxy serves DNS at the gateway; public resolvers back it up.
        let cmd = resolv_conf_cmd(&GVPROXY);
        let gw = cmd.find("nameserver 192.168.127.1").unwrap();
        let public = cmd.find("nameserver 1.1.1.1").unwrap();
        assert!(gw < public, "gateway DNS must be first");
        assert!(cmd.ends_with("> /etc/resolv.conf; "));
    }

    #[test]
    fn gvproxy_args_wire_config_vfkit_and_api_sockets() {
        let args = gvproxy_args("/run/net.sock", "/run/api.sock", "/run/gvproxy.yaml");
        let joined = args.join(" ");
        assert!(joined.contains("-config /run/gvproxy.yaml"));
        assert!(joined.contains("-listen-vfkit unixgram:///run/net.sock"));
        assert!(joined.contains("-listen unix:///run/api.sock"));
        // The forward rides the expose API, never argv.
        assert!(!joined.contains("-forward"));
    }

    #[test]
    fn gvproxy_config_suppresses_the_host_loopback_nat() {
        // gvproxy's defaults NAT 192.168.127.254 to the HOST loopback; a
        // non-empty nat + gatewayVirtualIPs referencing only TEST-NET-1 is the
        // only lever gvproxy offers to keep the guest away from 127.0.0.1.
        let yaml = gvproxy_config_yaml();
        assert!(yaml.contains("nat:"));
        assert!(yaml.contains("gatewayVirtualIPs:"));
        assert!(!yaml.contains("127.0.0.1"), "no host-loopback mapping");
        assert!(!yaml.contains("192.168.127.254"), "host addr never wired");
        assert!(yaml.contains("subnet: 192.168.127.0/24"));
        assert!(yaml.contains("gatewayIP: 192.168.127.1"));
    }

    #[test]
    fn gvproxy_expose_binds_loopback_and_targets_the_guest() {
        let body = gvproxy_expose_body(&loopback_map(9000, 8080));
        assert_eq!(
            body,
            "{\"local\":\"127.0.0.1:9000\",\"remote\":\"192.168.127.2:8080\"}"
        );
    }

    #[test]
    fn gvproxy_expose_body_binds_the_wildcard_for_an_unspecified_bind() {
        let body = gvproxy_expose_body(&map(Ipv4Addr::UNSPECIFIED, 9000, 8080));
        assert_eq!(
            body,
            "{\"local\":\"0.0.0.0:9000\",\"remote\":\"192.168.127.2:8080\"}"
        );
    }

    #[test]
    fn gvproxy_expose_body_reflects_an_explicit_non_loopback_bind() {
        let body = gvproxy_expose_body(&map(Ipv4Addr::new(100, 64, 0, 5), 9000, 8080));
        assert_eq!(
            body,
            "{\"local\":\"100.64.0.5:9000\",\"remote\":\"192.168.127.2:8080\"}"
        );
    }

    #[test]
    fn gvproxy_expose_request_is_well_formed_http() {
        let req = gvproxy_expose_request(&loopback_map(9000, 8080));
        assert!(req.starts_with("POST /services/forwarder/expose HTTP/1.1\r\n"));
        let body = req.split("\r\n\r\n").nth(1).unwrap();
        assert!(req.contains(&format!("Content-Length: {}\r\n", body.len())));
        assert!(req.contains("Connection: close\r\n"));
        assert!(body.contains("\"remote\":\"192.168.127.2:8080\""));
    }

    #[test]
    fn http_response_ok_token_matches_the_status() {
        assert!(http_response_ok("HTTP/1.1 200 OK\r\n"));
        assert!(!http_response_ok("HTTP/1.1 400 Bad Request\r\n"));
        // A 200 elsewhere in the line must not false-positive.
        assert!(!http_response_ok("HTTP/1.1 500 error-200\r\n"));
    }
}
