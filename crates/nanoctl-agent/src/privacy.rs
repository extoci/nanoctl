//! Takes people and computers out of everything nanoctl hands over: debug reports and recordings.
//!
//! This runs on the finished text, so new log lines and events are covered without doing anything.
//! The same device, account or address always gets the same replacement within one file, so the
//! story stays readable.
use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
};

use aho_corasick::{AhoCorasick, MatchKind};
use serde_json::Value;

use crate::tailnet::Tailnet;

/// Names that fit thousands of computers tell nobody apart, and replacing them garbles the log.
const GENERIC: &[&str] = &[
    "admin",
    "administrator",
    "agent",
    "android",
    "audio",
    "computer",
    "default",
    "desktop",
    "direct",
    "display",
    "error",
    "game",
    "gaming",
    "host",
    "ios",
    "ipad",
    "iphone",
    "laptop",
    "linux",
    "localhost",
    "mac",
    "macbook",
    "macos",
    "media",
    "nanoctl",
    "phone",
    "public",
    "relay",
    "root",
    "runner",
    "server",
    "session",
    "system",
    "user",
    "video",
    "viewer",
    "windows",
];
/// These hold words from nanoctl's own vocabulary.
const OWN_WORDS: &[&str] = &[
    "event", "cat", "role", "platform", "target", "level", "codec",
];

#[derive(Default)]
pub struct Scrubber {
    names: Option<AhoCorasick>,
    /// What replaces each pattern in `names`.
    replacements: Vec<String>,
    addresses: HashMap<IpAddr, String>,
    found: HashMap<String, String>,
}

/// One computer under all of its names.
#[derive(Default)]
struct Device {
    names: Vec<String>,
    ips: Vec<IpAddr>,
}

impl Scrubber {
    /// Knows this computer, its user and every device in the tailnet.
    pub async fn for_tailnet(tailnet: &dyn Tailnet) -> Self {
        let node = tailnet.status().await.unwrap_or_default();
        let mut peers = tailnet.peers().await.unwrap_or_default();
        // Two files from the same tailnet then use the same numbers.
        peers.sort_by(|a, b| a.dns_name.cmp(&b.dns_name));
        let own_name = hostname::get().unwrap_or_default();
        let mut devices = vec![Device {
            names: vec![
                node.host_name,
                node.dns_name,
                own_name.to_string_lossy().into_owned(),
            ],
            ips: node.ips,
        }];
        devices.extend(peers.into_iter().map(|peer| Device {
            names: vec![peer.host_name, peer.dns_name],
            ips: peer.ips,
        }));
        let user = ["USERNAME", "USER"]
            .iter()
            .filter_map(|name| std::env::var(name).ok())
            .chain([node.owner])
            .collect();
        Self::new(devices, user)
    }

    fn new(devices: Vec<Device>, people: Vec<String>) -> Self {
        let mut patterns: Vec<(String, String)> = Vec::new();
        let mut addresses = HashMap::new();
        for (index, device) in devices.into_iter().enumerate() {
            let label = match index {
                0 => "this-host".to_owned(),
                n => format!("device-{n}"),
            };
            for name in device.names {
                let name = name.trim_end_matches('.');
                if let Some((short, tailnet)) = name.split_once('.') {
                    patterns.push((short.to_owned(), label.clone()));
                    patterns.push((tailnet.to_owned(), "tailnet".to_owned()));
                }
                patterns.push((name.to_owned(), label.clone()));
            }
            for ip in device.ips {
                addresses.insert(ip, label.clone());
            }
        }
        patterns.extend(people.into_iter().map(|name| (name, "someone".to_owned())));
        patterns.retain(|(name, _)| {
            name.len() > 2 && !GENERIC.iter().any(|word| name.eq_ignore_ascii_case(word))
        });
        let (names, replacements): (Vec<_>, Vec<_>) = patterns.into_iter().unzip();
        Self {
            names: AhoCorasick::builder()
                .ascii_case_insensitive(true)
                .match_kind(MatchKind::LeftmostLongest)
                .build(names)
                .ok(),
            replacements,
            addresses,
            found: HashMap::new(),
        }
    }

    /// Cleans every text in an event. Says whether anything changed.
    pub fn event(&mut self, value: &mut Value) -> bool {
        match value {
            Value::String(text) => match self.replace(text) {
                Some(clean) => {
                    *text = clean;
                    true
                }
                None => false,
            },
            Value::Array(items) => items
                .iter_mut()
                .fold(false, |changed, item| self.event(item) | changed),
            Value::Object(fields) => fields
                .iter_mut()
                .filter(|(name, value)| !(value.is_string() && OWN_WORDS.contains(&name.as_str())))
                .fold(false, |changed, (_, value)| self.event(value) | changed),
            _ => false,
        }
    }

    pub fn text(&mut self, text: &str) -> String {
        self.replace(text).unwrap_or_else(|| text.to_owned())
    }

    fn replace(&mut self, text: &str) -> Option<String> {
        // Accounts and addresses first. A device's full name can contain one.
        let addressed = self.replace_tokens(text);
        let named = self.replace_names(addressed.as_deref().unwrap_or(text));
        named.or(addressed)
    }

    fn replace_names(&self, text: &str) -> Option<String> {
        let inside_word = |byte: Option<&u8>| byte.is_some_and(u8::is_ascii_alphanumeric);
        let bytes = text.as_bytes();
        let mut out = String::new();
        let mut done = 0;
        for found in self.names.as_ref()?.find_iter(text) {
            if inside_word(found.start().checked_sub(1).and_then(|at| bytes.get(at)))
                || inside_word(bytes.get(found.end()))
            {
                continue;
            }
            out.push_str(&text[done..found.start()]);
            out.push_str(&self.replacements[found.pattern().as_usize()]);
            done = found.end();
        }
        (done > 0).then(|| out + &text[done..])
    }

    /// Mail addresses, logins, IP addresses and hardware addresses.
    fn replace_tokens(&mut self, text: &str) -> Option<String> {
        if !text.contains(['@', '.', ':']) {
            return None;
        }
        let part = |c: char| c.is_ascii_alphanumeric() || "@.:_+-".contains(c);
        let mut out = String::new();
        let mut changed = false;
        let mut rest = text;
        while let Some(start) = rest.find(part) {
            out.push_str(&rest[..start]);
            rest = &rest[start..];
            let end = rest.find(|c| !part(c)).unwrap_or(rest.len());
            let token = &rest[..end];
            match self.replace_token(token) {
                Some(clean) => {
                    out.push_str(&clean);
                    changed = true;
                }
                None => out.push_str(token),
            }
            rest = &rest[end..];
        }
        out.push_str(rest);
        changed.then_some(out)
    }

    fn replace_token(&mut self, token: &str) -> Option<String> {
        // Punctuation after an address is not part of it, but "fd7a::" ends in colons.
        let trimmed = token.trim_end_matches(['.', ':']);
        let tail = &token[trimmed.len()..];
        if let Some((name, place)) = trimmed.split_once('@') {
            return (!name.is_empty() && !place.is_empty())
                .then(|| self.number("account", trimmed) + tail);
        }
        for candidate in [token, trimmed] {
            if let Ok(ip) = candidate.parse::<Ipv6Addr>() {
                return Some(self.address(ip.into())? + &token[candidate.len()..]);
            }
        }
        let is_hardware = trimmed.len() == 17
            && trimmed.split([':', '-']).count() == 6
            && trimmed
                .split([':', '-'])
                .all(|pair| pair.len() == 2 && pair.bytes().all(|b| b.is_ascii_hexdigit()));
        if is_hardware {
            return Some(self.number("hardware", trimmed) + tail);
        }
        // A device that has left the tailnet can still be in an older log.
        let host = trimmed.split(':').next().unwrap_or_default();
        if host.to_ascii_lowercase().ends_with(".ts.net")
            && self
                .names
                .as_ref()
                .is_none_or(|names| !names.is_match(host))
        {
            return Some(self.number("unknown-device", host) + &token[host.len()..]);
        }
        // An address can come with a port, or with a label in front.
        let mut changed = false;
        let parts: Vec<String> = trimmed
            .split(':')
            .map(|part| {
                match part
                    .parse::<Ipv4Addr>()
                    .ok()
                    .and_then(|ip| self.address(ip.into()))
                {
                    Some(clean) => {
                        changed = true;
                        clean
                    }
                    None => part.to_owned(),
                }
            })
            .collect();
        changed.then(|| parts.join(":") + tail)
    }

    fn address(&mut self, ip: IpAddr) -> Option<String> {
        let ip = ip.to_canonical();
        if ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() {
            return None;
        }
        if let Some(device) = self.addresses.get(&ip) {
            return Some(device.clone());
        }
        // Which kind it is explains most connection problems.
        let kind = match ip {
            _ if crate::tailnet::is_tailnet_ip(ip) => "tailnet-ip",
            IpAddr::V4(ip) if ip.is_private() || ip.is_link_local() => "local-ip",
            IpAddr::V6(ip) if ip.is_unique_local() || ip.is_unicast_link_local() => "local-ip",
            _ => "public-ip",
        };
        Some(self.number(kind, &ip.to_string()))
    }

    fn number(&mut self, kind: &str, what: &str) -> String {
        let next = self.found.len() + 1;
        self.found
            .entry(what.to_ascii_lowercase())
            .or_insert_with(|| format!("{kind}-{next}"))
            .clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn scrubber() -> Scrubber {
        Scrubber::new(
            vec![
                Device {
                    names: vec!["Workhorse".into(), "workhorse.tail12ab.ts.net.".into()],
                    ips: vec!["100.64.0.1".parse().unwrap()],
                },
                Device {
                    names: vec!["Windows".into(), "pocket.tail12ab.ts.net".into()],
                    ips: vec!["fd7a:115c:a1e0::1".parse().unwrap()],
                },
            ],
            vec!["jane".into()],
        )
    }

    #[test]
    fn names_addresses_and_accounts_go_and_everything_else_stays() {
        let mut scrubber = scrubber();
        for (before, after) in [
            (
                "https://workhorse.tail12ab.ts.net:7337 and WORKHORSE",
                "https://this-host:7337 and this-host",
            ),
            (
                "pocket (iOS): direct 100.64.0.1:41641",
                "device-1 (iOS): direct this-host:41641",
            ),
            ("[fd7a:115c:a1e0::1]:7337", "[device-1]:7337"),
            (r"C:\Users\jane\AppData", r"C:\Users\someone\AppData"),
            ("identity=jane@example.org: no", "identity=account-1: no"),
            (
                "peer udp:192.168.1.20:5000, 8.8.8.8.",
                "peer udp:local-ip-2:5000, public-ip-3.",
            ),
            ("again 192.168.1.20", "again local-ip-2"),
            ("old.tail7.ts.net:7337", "unknown-device-4:7337"),
            ("pad 00:1a:7D:da:71:13", "pad hardware-5"),
        ] {
            assert_eq!(scrubber.text(before), after);
        }
        for same in [
            "nanoctl::media Windows 10.0.26100.1 driver 32.0.15.7283 at 12:30:45.123Z",
            "listening on 127.0.0.1:7337 and [::]:7337",
            "workhorses took 3.5 ms: ok",
        ] {
            assert_eq!(scrubber.text(same), same);
        }
    }

    #[test]
    fn events_keep_their_shape() {
        let mut event = json!({"event": "host.video", "platform": "jane", "rtt_ms": 4.5,
            "active_peers": ["pocket (iOS): direct"], "build": {"hostname": "workhorse"}});
        assert!(scrubber().event(&mut event));
        assert_eq!(
            event,
            json!({"event": "host.video", "platform": "jane", "rtt_ms": 4.5,
                "active_peers": ["device-1 (iOS): direct"], "build": {"hostname": "this-host"}})
        );
        assert!(!scrubber().event(&mut json!({"event": "video.frame", "codec": "av1"})));
    }
}
