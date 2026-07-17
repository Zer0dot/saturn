//! Guest network configuration for the passt-backed net device.
//!
//! Adding any `krun_add_net_*` device disables libkrun's TSI backend, so the
//! guest gets its own network namespace where `127.0.0.1` stays guest-internal
//! (closing the TSI host-loopback leak). passt runs host-side as the userspace
//! backend on a fixed `172.16.0.0/24` link: the guest is `172.16.0.2`, the
//! gateway `172.16.0.1`. The guest kernel comes up with the interface down and
//! no route, and the tenant rootfs ships no `ip`/`dhcp` client — but it does ship
//! `python3`. A small python preamble (delivered over the boot share, run before
//! the entrypoint exec) brings `eth0` up with the static address and default
//! route via raw ioctls + netlink.

/// Fixed guest link, mirroring passt's `-a/-g/-n`. Not derived from the host
/// network — a deterministic private /24 the host never routes.
pub const GUEST_ADDR: &str = "172.16.0.2";
pub const GATEWAY_ADDR: &str = "172.16.0.1";
pub const NETMASK: &str = "255.255.255.0";
/// passt's `-n` (prefix length) — must match [`NETMASK`]. Consumed only by the
/// libkrun boot path (via `passt_args`).
#[cfg_attr(not(feature = "libkrun"), allow(dead_code))]
pub const PREFIX_LEN: &str = "24";

/// The guest MAC for the virtio-net device (locally-administered, unicast).
#[cfg_attr(not(feature = "libkrun"), allow(dead_code))]
pub const GUEST_MAC: [u8; 6] = [0x5a, 0x94, 0x00, 0x00, 0x00, 0x01];

/// virtio-net feature bits passt activates (`COMPAT_NET_FEATURES` in libkrun.h:
/// CSUM | GUEST_CSUM | GUEST_TSO4 | GUEST_UFO | HOST_TSO4 | HOST_UFO). The
/// fd-variant of `krun_add_net_unixstream` fails device activation (a vcpu
/// `BadActivate` panic) with `features == 0`; these bits are what makes it stick.
#[cfg_attr(not(feature = "libkrun"), allow(dead_code))]
pub const COMPAT_NET_FEATURES: u32 = 0x4c83;

/// Basename of the guest netcfg script staged on the boot share alongside the env
/// file; the init preamble runs it before unmounting the share.
pub const SCRIPT_NAME: &str = "netcfg.py";

/// The guest netcfg script: set `172.16.0.2/24` on `eth0`, bring it up, and add a
/// default route via `172.16.0.1`, using only python3 stdlib (the rootfs has no
/// `ip`/`ifconfig`/dhcp client). Best-effort — any failure leaves the guest
/// without egress but must not wedge boot, so the init line runs it non-fatally.
pub fn guest_script() -> String {
    format!(
        "import socket as k,struct,fcntl,os\n\
         I=b'eth0';s=k.socket(k.AF_INET,k.SOCK_DGRAM)\n\
         def r(o,a):fcntl.ioctl(s,o,struct.pack('16sH2s4s8s',I,2,b'\\0\\0',k.inet_aton(a),b'\\0'*8))\n\
         r(0x8916,'{GUEST_ADDR}');r(0x891C,'{NETMASK}')\n\
         f=struct.unpack('16sH',fcntl.ioctl(s,0x8913,struct.pack('16sH',I,0))[:18])[1]\n\
         fcntl.ioctl(s,0x8914,struct.pack('16sH',I,f|1))\n\
         x=k.if_nametoindex('eth0');n=k.socket(k.AF_NETLINK,k.SOCK_RAW,0);n.bind((0,0))\n\
         def a(t,d):l=4+len(d);return struct.pack('HH',l,t)+d+b'\\0'*((4-l%4)%4)\n\
         m=struct.pack('BBBBBBBBI',2,0,0,0,254,3,0,1,0)+a(1,k.inet_aton('0.0.0.0'))+a(5,k.inet_aton('{GATEWAY_ADDR}'))+a(4,struct.pack('I',x))\n\
         n.send(struct.pack('IHHII',16+len(m),24,1|0x400|4,1,os.getpid())+m)\n"
    )
}

/// Host loopback address the host->guest forwards bind to. Scoping the `-t`
/// forward keeps the guest reachable only from the host, never the LAN.
#[cfg_attr(not(feature = "libkrun"), allow(dead_code))]
pub const FORWARD_BIND_ADDR: &str = "127.0.0.1";

/// passt argv (after the binary path) for one boot: foreground, its control
/// socket at `sock`, the fixed guest link, and a host->guest TCP forward for each
/// `(host, guest)` pair in `forwards`. passt runs its own DHCP/NDP + NAT; the
/// host->guest forward replaces `krun_set_port_map`, which returns `-ENOTSUP`
/// once a net device disables TSI.
///
/// `--map-host-loopback none` / `--map-guest-addr none` disable passt's default
/// guest->host redirections: without them the guest reaches the host's loopback
/// (via the gateway address) and global services, reopening the TSI leak this
/// device exists to close. Each `-t` forward binds `127.0.0.1` so the guest is
/// reachable from the host only, not the LAN.
#[cfg_attr(not(feature = "libkrun"), allow(dead_code))]
pub fn passt_args(sock: &str, forwards: &[(u16, u16)]) -> Vec<String> {
    let mut args = vec![
        "-f".to_string(),
        "-s".to_string(),
        sock.to_string(),
        "-a".to_string(),
        GUEST_ADDR.to_string(),
        "-n".to_string(),
        PREFIX_LEN.to_string(),
        "-g".to_string(),
        GATEWAY_ADDR.to_string(),
        "--map-host-loopback".to_string(),
        "none".to_string(),
        "--map-guest-addr".to_string(),
        "none".to_string(),
    ];
    for (host, guest) in forwards {
        args.push("-t".to_string());
        args.push(format!("{FORWARD_BIND_ADDR}/{host}:{guest}"));
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passt_args_pin_the_guest_link_and_forward() {
        let args = passt_args("/run/passt.sock", &[(8080, 8080)]);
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
        let args = passt_args("/s", &[(8080, 8080)]);
        let joined = args.join(" ");
        assert!(joined.contains("--map-host-loopback none"));
        assert!(joined.contains("--map-guest-addr none"));
    }

    #[test]
    fn passt_forwards_bind_loopback_only() {
        // Every -t forward must be loopback-scoped so the guest is reachable
        // from the host, never the LAN (unqualified -t binds all interfaces).
        let args = passt_args("/s", &[(18090, 8080), (9099, 9099)]);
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
        let args = passt_args("/s", &[(18090, 8080), (9099, 9099)]);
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
    fn guest_script_sets_address_gateway_and_brings_up_the_interface() {
        let s = guest_script();
        // The address + gateway must be the ones passt pins, and the SIOCSIFFLAGS
        // ioctl (0x8914) with the IFF_UP bit must run to bring eth0 up.
        assert!(s.contains("172.16.0.2"));
        assert!(s.contains("172.16.0.1"));
        assert!(s.contains("0x8914"));
        assert!(s.contains("eth0"));
        // No embedded double-quote: the init script that references it rides the
        // guest kernel cmdline, whose transport splits on unescaped quotes.
        assert!(!s.contains('"'));
    }

    #[test]
    fn compat_net_features_is_the_libkrun_passt_bitset() {
        // CSUM|GUEST_CSUM|GUEST_TSO4|GUEST_UFO|HOST_TSO4|HOST_UFO per libkrun.h.
        let expected = (1 << 0) | (1 << 1) | (1 << 7) | (1 << 10) | (1 << 11) | (1 << 14);
        assert_eq!(COMPAT_NET_FEATURES, expected);
    }
}
