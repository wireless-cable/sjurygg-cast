//! Device data from discovery: names (trust boundary B3) and the address to use (REQ-DSC-003).

use std::net::IpAddr;

/// Maximum length of a device name, in characters.
pub const MAX_NAME_CHARS: usize = 64;

/// True for a Unicode format character (category Cf): bidi overrides, zero-width characters, tags.
/// ponytail: ranges copied from Unicode 16.0 (Python `unicodedata`); refresh them when Unicode adds Cf characters.
fn is_format(c: char) -> bool {
    matches!(c,
        '\u{AD}' | '\u{600}'..='\u{605}' | '\u{61C}' | '\u{6DD}' | '\u{70F}' | '\u{890}'..='\u{891}'
        | '\u{8E2}' | '\u{180E}' | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}'
        | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{206F}' | '\u{FEFF}' | '\u{FFF9}'..='\u{FFFB}'
        | '\u{110BD}' | '\u{110CD}' | '\u{13430}'..='\u{1343F}' | '\u{1BCA0}'..='\u{1BCA3}'
        | '\u{1D173}'..='\u{1D17A}' | '\u{E0001}' | '\u{E0020}'..='\u{E007F}')
}

/// Control (Cc), format (Cf), line separator (Zl) and paragraph separator (Zp) characters. A file-manager menu
/// drops a line break, so a name or ID with one would differ there from the real one.
fn removed(c: char) -> bool {
    c.is_control() || is_format(c) || matches!(c, '\u{2028}' | '\u{2029}')
}

/// Blank characters that are not white space in Unicode: the Braille blank and the Hangul fillers.
const BLANK: [char; 5] = ['\u{2800}', '\u{3164}', '\u{115F}', '\u{1160}', '\u{FFA0}'];

/// Removes control, format, line and paragraph separator characters.
pub fn strip(raw: &str) -> String {
    raw.chars().filter(|&c| !removed(c)).collect()
}

/// A device name for the user: [`strip`], then one space for each run of white space or [`BLANK`] characters, no space
/// at the ends, and at most [`MAX_NAME_CHARS`] characters. A long run would push the text after the name out of view.
pub fn sanitize_name(raw: &str) -> String {
    let text = strip(raw).replace(BLANK, " ");
    let words: Vec<&str> = text.split_whitespace().collect();
    let name: String = words.join(" ").chars().take(MAX_NAME_CHARS).collect();
    name.trim_end().to_owned()
}

/// Largest device text, in characters, that reaches a log line or the user (trust boundary B4).
pub const MAX_DEVICE_TEXT: usize = 256;

/// Cleans text from a receiver (an error reason, a message) before it reaches a log line or the user (B4, §8.2):
/// removes the characters of [`removed`], replaces each `/t/<32 hex digits>` with `/t/<token>`, and cuts the
/// text to [`MAX_DEVICE_TEXT`] characters.
pub fn sanitize_device_text(raw: &str) -> String {
    let text = strip(raw);
    let mut out = String::with_capacity(text.len());
    let mut rest = text.as_str();
    while let Some(i) = rest.find("/t/") {
        let (head, tail) = rest.split_at(i + 3);
        out.push_str(head);
        let hex = tail.bytes().take_while(u8::is_ascii_hexdigit).count();
        if hex == 32 {
            out.push_str("<token>");
            rest = &tail[32..];
        } else {
            rest = tail;
        }
    }
    out.push_str(rest);
    out.chars().take(MAX_DEVICE_TEXT).collect()
}

/// A subnet of a local LAN interface: up, not loopback, not virtual. The daemon reads the list.
pub type LocalNet = (IpAddr, u8);

/// A link-local address: IPv4 169.254/16 or IPv6 fe80::/10. A socket address without a scope ID cannot reach it.
pub fn is_link_local(a: IpAddr) -> bool {
    match a {
        IpAddr::V4(v4) => v4.is_link_local(),
        IpAddr::V6(v6) => v6.is_unicast_link_local(),
    }
}

/// True when `a` is in the subnet `net`. A link-local address is never in a subnet.
pub fn in_net(a: IpAddr, (net, prefix): LocalNet) -> bool {
    let bits = |x: IpAddr| match x {
        IpAddr::V4(v4) => (u128::from(u32::from(v4)), 32u32),
        IpAddr::V6(v6) => (u128::from(v6), 128),
    };
    let ((a_bits, len), (n, net_len)) = (bits(a), bits(net));
    let shift = net_len.saturating_sub(u32::from(prefix));
    !is_link_local(a)
        && len == net_len
        && a_bits.checked_shr(shift).unwrap_or(0) == n.checked_shr(shift).unwrap_or(0)
}

/// Picks the address to cast to (REQ-DSC-003): a private IPv4 address, then any other IPv4 address, then IPv6.
/// In each class, an address in the subnet of a LAN interface comes first. The address value breaks a tie, so the
/// order of the discovery answers does not change the choice. A link-local address, and after it a loopback
/// address, is used only when the device has no other address. The daemon calls it again after each address
/// change of a device.
pub fn preferred_address(addresses: &[IpAddr], lan: &[LocalNet]) -> Option<IpAddr> {
    addresses.iter().copied().min_by_key(|&a| {
        let last = match a {
            _ if a.is_loopback() => 2,
            _ if is_link_local(a) => 1,
            _ => 0,
        };
        let class = match a {
            IpAddr::V4(v4) if v4.is_private() => 0,
            IpAddr::V4(_) => 1,
            IpAddr::V6(_) => 2,
        };
        (last, class, !lan.iter().any(|&n| in_net(a, n)), a)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// U+2028 and U+2029 do not reach a name, an ID or device text.
    #[test]
    fn line_and_paragraph_separators_are_removed() {
        assert_eq!(sanitize_name("a\u{2028}b\u{2029}c"), "abc");
        assert_eq!(sanitize_device_text("a\u{2028}b\u{2029}c"), "abc");
    }

    #[test]
    fn ut_dsc_003_prefers_ipv4_lan_address() {
        let ula = IpAddr::from([0xfd00u16, 0, 0, 0, 0, 0, 0, 1]);
        let lan = IpAddr::from([172, 20, 38, 80]);
        let public = IpAddr::from([192, 0, 2, 1]);
        assert_eq!(preferred_address(&[], &[]), None);
        // First report: only an IPv6 ULA address.
        assert_eq!(preferred_address(&[ula], &[]), Some(ula));
        // Later report adds IPv4: IPv4 wins.
        assert_eq!(preferred_address(&[ula, public], &[]), Some(public));
        assert_eq!(preferred_address(&[ula, public, lan], &[]), Some(lan));
    }

    /// The receiver announces its docker bridge address, its LAN address and loopback, in any order. The
    /// LAN interface is eth0 172.20.0.0/24; the bridge interface is virtual, so it is not in the list.
    #[test]
    fn ut_dsc_003_prefers_the_lan_interface_subnet() {
        let bridge = IpAddr::from([172, 18, 0, 1]);
        let lan = IpAddr::from([172, 20, 0, 3]);
        let lo = IpAddr::from([127, 0, 0, 1]);
        let nets = [(IpAddr::from([172, 20, 0, 0]), 24)];
        for order in [[bridge, lan, lo], [lo, bridge, lan], [lan, lo, bridge]] {
            assert_eq!(preferred_address(&order, &nets), Some(lan), "{order:?}");
        }
        // Not in a LAN subnet: the smaller private address, in each order.
        let other = IpAddr::from([192, 168, 9, 9]);
        assert_eq!(preferred_address(&[other, bridge], &nets), Some(bridge));
        assert_eq!(preferred_address(&[bridge, other], &nets), Some(bridge));
        // Loopback only when there is no other address (a receiver on this host).
        assert_eq!(preferred_address(&[lo], &nets), Some(lo));
        assert_eq!(
            preferred_address(&[lo, IpAddr::from([0xfd00u16, 0, 0, 0, 0, 0, 0, 1])], &nets)
                .map(|a| a.is_loopback()),
            Some(false)
        );
        // A /16 and an IPv6 subnet.
        assert!(in_net(bridge, (IpAddr::from([172, 18, 5, 0]), 16)));
        assert!(!in_net(bridge, (IpAddr::from([172, 19, 0, 0]), 16)));
        assert!(!in_net(
            bridge,
            (IpAddr::from([0u16, 0, 0, 0, 0, 0, 0, 0]), 0)
        ));
        let v6 = IpAddr::from([0xfd00u16, 0, 0, 0, 0, 0, 0, 1]);
        assert!(in_net(
            v6,
            (IpAddr::from([0xfd00u16, 0, 0, 0, 0, 0, 0, 0]), 64)
        ));
        // Edges: IPv4 /0 and /32, IPv6 /0.
        assert!(in_net(bridge, (IpAddr::from([1, 2, 3, 4]), 0)));
        assert!(in_net(bridge, (bridge, 32)));
        assert!(!in_net(bridge, (IpAddr::from([172, 18, 0, 2]), 32)));
        assert!(in_net(
            v6,
            (IpAddr::from([0x2001u16, 0, 0, 0, 0, 0, 0, 0]), 0)
        ));
    }

    /// Each NIC has an fe80::/64 address, but a link-local address has no scope in a socket address. It is
    /// never in a subnet and is used only when the device has no other address. IPv4 comes before IPv6 also when
    /// only the IPv6 address is in a LAN subnet.
    #[test]
    fn ut_dsc_003_link_local_last_and_ipv4_first() {
        let fe80 = IpAddr::from([0xfe80u16, 0, 0, 0, 0, 0, 0, 1]);
        let off = IpAddr::from([10, 1, 2, 3]);
        let ula = IpAddr::from([0xfd00u16, 0, 0, 0, 0, 0, 0, 7]);
        let nets = [
            (IpAddr::from([0xfe80u16, 0, 0, 0, 0, 0, 0, 0]), 64),
            (IpAddr::from([172, 20, 0, 0]), 24),
            (IpAddr::from([0xfd00u16, 0, 0, 0, 0, 0, 0, 0]), 64),
        ];
        assert!(!in_net(fe80, nets[0]));
        assert_eq!(preferred_address(&[fe80, off], &nets), Some(off));
        assert_eq!(preferred_address(&[ula, off], &nets), Some(off));
        assert_eq!(preferred_address(&[fe80, ula], &nets), Some(ula));
        let v4ll = IpAddr::from([169, 254, 1, 1]);
        assert_eq!(preferred_address(&[v4ll, ula], &nets), Some(ula));
        assert_eq!(preferred_address(&[fe80], &nets), Some(fe80));
    }

    #[test]
    fn b3_sanitize_strips_control_characters() {
        assert_eq!(
            sanitize_name("Living\u{1b}[31m room\n\u{7f}TV"),
            "Living[31m roomTV"
        );
    }

    #[test]
    fn b3_sanitize_strips_format_characters() {
        assert_eq!(
            sanitize_name("Living\u{202e}VT moor\u{200b}\u{feff}\u{e0041}x"),
            "LivingVT moorx"
        );
    }

    /// A run of blank characters cannot push the protocol text of a menu row out of view.
    #[test]
    fn b3_sanitize_makes_one_space_of_blank_characters() {
        for blank in [
            ' ', '\u{A0}', '\u{2003}', '\u{3000}', '\u{2800}', '\u{3164}', '\u{115F}', '\u{1160}',
            '\u{FFA0}',
        ] {
            let run = blank.to_string().repeat(70);
            let raw = format!("{run}TV{run}\u{200b} {run}Desk{run}");
            assert_eq!(sanitize_name(&raw), "TV Desk", "{blank:?}");
            assert_eq!(sanitize_name(&run), "", "{blank:?}");
        }
        // The cut is after the 64th character, which is a space here.
        let cut = format!("{} b", "a".repeat(63));
        assert_eq!(sanitize_name(&cut), "a".repeat(63));
        for normal in [
            "Café Zoë",
            "客廳 電視",
            "거실 TV",
            "TV 📺 👍🏽",
            "a_b — c · d",
        ] {
            assert_eq!(sanitize_name(normal), normal);
        }
    }

    #[test]
    fn b4_device_text_is_clean_and_has_no_token() {
        let tok = "0123456789abcdefABCDEF0123456789";
        let raw = format!(
            "load \u{1b}[31mfailed\u{202e}: http://172.20.0.2:47800/t/{tok}?x and /t/{tok}"
        );
        assert_eq!(
            sanitize_device_text(&raw),
            "load [31mfailed: http://172.20.0.2:47800/t/<token>?x and /t/<token>"
        );
        // Not 32 hex digits: kept.
        assert_eq!(sanitize_device_text("/t/abc /t/"), "/t/abc /t/");
        assert_eq!(
            sanitize_device_text(&"電".repeat(300)).chars().count(),
            MAX_DEVICE_TEXT
        );
        // A token hidden by a control character is still found.
        let split = format!("/t/{}\u{7}{}", &tok[..10], &tok[10..]);
        assert_eq!(sanitize_device_text(&split), "/t/<token>");
    }

    #[test]
    fn b3_sanitize_cuts_to_64_chars_on_char_boundary() {
        let long = "電".repeat(100);
        let name = sanitize_name(&long);
        assert_eq!(name.chars().count(), 64);
        assert_eq!(name, "電".repeat(64));
        assert_eq!(sanitize_name("Living Room TV"), "Living Room TV");
    }
}
