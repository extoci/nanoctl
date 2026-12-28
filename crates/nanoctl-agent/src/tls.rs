use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use rustls::{
    ServerConfig,
    pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
};

use crate::{
    config::{AgentConfig, TailnetConfig, TlsMode},
    tailnet::{Node, Tailnet},
};

pub const CERT_HINT: &str = "enable HTTPS certificates in the Tailscale admin DNS settings (https://login.tailscale.com/admin/dns), and permit the agent user to run tailscale cert (configure the tailscaled operator or run the agent with the required permissions)";
const RENEW_BEFORE: i64 = 14 * 24 * 60 * 60;

pub struct TlsState {
    pub config: Option<Arc<ServerConfig>>,
    pub detail: String,
}

struct StagingDirectory(PathBuf);

impl Drop for StagingDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub fn validate_dns_name(dns: &str) -> Result<()> {
    if dns.len() > 253
        || !dns.ends_with(".ts.net")
        || dns.split('.').any(|label| {
            label.is_empty()
                || label.len() > 63
                || label.starts_with('-')
                || label.ends_with('-')
                || !label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
    {
        bail!("invalid MagicDNS certificate name");
    }
    Ok(())
}

pub fn cert_paths(root: &Path, dns: &str) -> Result<(PathBuf, PathBuf)> {
    validate_dns_name(dns)?;
    Ok((
        root.join(format!("{dns}.crt")),
        root.join(format!("{dns}.key")),
    ))
}

pub fn needs_renewal(expiry: Option<i64>, now: i64) -> bool {
    expiry.is_none_or(|expiry| expiry.saturating_sub(now) <= RENEW_BEFORE)
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn directory() -> Result<PathBuf> {
    Ok(AgentConfig::default_path()?
        .parent()
        .context("configuration has no parent")?
        .join("tls"))
}

fn private(path: &Path, directory: bool) -> Result<()> {
    if fs::symlink_metadata(path)?.file_type().is_symlink() {
        bail!("TLS path must not be a symlink");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(
            path,
            fs::Permissions::from_mode(if directory { 0o700 } else { 0o600 }),
        )?;
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let output = std::process::Command::new("whoami")
            .creation_flags(0x08000000)
            .output()?;
        if !output.status.success() {
            bail!("cannot determine TLS file owner");
        }
        let user = String::from_utf8(output.stdout)?.trim().to_owned();
        let grant = format!("{user}:{}", if directory { "(OI)(CI)F" } else { "F" });
        let status = std::process::Command::new("icacls")
            .creation_flags(0x08000000)
            .arg(path)
            .args(["/inheritance:r", "/grant:r", &grant])
            .output()?;
        if !status.status.success() {
            bail!("cannot restrict TLS file permissions");
        }
    }
    Ok(())
}

struct ParsedLeafCert {
    not_before: i64,
    not_after: i64,
    dns_names: Vec<String>,
}

/// Minimal DER TLV reader for extracting validity timestamps and SAN DNS names
/// from a leaf X.509 certificate without pulling in an external ASN.1 crate tree.
fn read_der_tlv(input: &[u8]) -> Result<(u8, &[u8], &[u8])> {
    let (&tag, rest) = input
        .split_first()
        .context("invalid TLS certificate: truncated tag")?;
    let (&len_byte, rest) = rest
        .split_first()
        .context("invalid TLS certificate: truncated length")?;
    let (len, rest) = if len_byte & 0x80 == 0 {
        (usize::from(len_byte), rest)
    } else {
        let count = usize::from(len_byte & 0x7f);
        if count == 0 || count > std::mem::size_of::<usize>() || rest.len() < count {
            bail!("invalid TLS certificate: unsupported DER length");
        }
        let mut len = 0usize;
        for &b in &rest[..count] {
            len = (len << 8) | usize::from(b);
        }
        (len, &rest[count..])
    };
    if rest.len() < len {
        bail!("invalid TLS certificate: truncated value");
    }
    Ok((tag, &rest[..len], &rest[len..]))
}

fn parse_two_digits(bytes: &[u8]) -> Result<i64> {
    if bytes.len() != 2 || !bytes[0].is_ascii_digit() || !bytes[1].is_ascii_digit() {
        bail!("invalid TLS certificate: malformed timestamp");
    }
    Ok(i64::from(bytes[0] - b'0') * 10 + i64::from(bytes[1] - b'0'))
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn parse_x509_time(tag: u8, bytes: &[u8]) -> Result<i64> {
    let (year, rest) = match tag {
        0x17 if bytes.len() == 13 && bytes[12] == b'Z' => {
            let yy = parse_two_digits(&bytes[0..2])?;
            let year = if yy >= 50 { 1900 + yy } else { 2000 + yy };
            (year, &bytes[2..12])
        }
        0x18 if bytes.len() == 15 && bytes[14] == b'Z' => {
            let hi = parse_two_digits(&bytes[0..2])?;
            let lo = parse_two_digits(&bytes[2..4])?;
            (hi * 100 + lo, &bytes[4..14])
        }
        _ => bail!("invalid TLS certificate: unsupported time encoding"),
    };
    let month = parse_two_digits(&rest[0..2])?;
    let day = parse_two_digits(&rest[2..4])?;
    let hour = parse_two_digits(&rest[4..6])?;
    let min = parse_two_digits(&rest[6..8])?;
    let sec = parse_two_digits(&rest[8..10])?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&min)
        || !(0..=60).contains(&sec)
    {
        bail!("invalid TLS certificate: out-of-range timestamp");
    }
    Ok(days_from_civil(year, month, day) * 86_400 + hour * 3_600 + min * 60 + sec)
}

fn parse_leaf_cert(der: &[u8]) -> Result<ParsedLeafCert> {
    const SAN_OID: &[u8] = &[0x55, 0x1d, 0x11]; // 2.5.29.17

    let (cert_tag, cert_body, _) = read_der_tlv(der)?;
    if cert_tag != 0x30 {
        bail!("invalid TLS certificate");
    }
    let (tbs_tag, mut tbs, _) = read_der_tlv(cert_body)?;
    if tbs_tag != 0x30 {
        bail!("invalid TLS certificate");
    }
    // Optional explicit [0] version
    if tbs.first() == Some(&0xa0) {
        let (_, _, rest) = read_der_tlv(tbs)?;
        tbs = rest;
    }
    // serialNumber, signature, issuer
    for _ in 0..3 {
        let (_, _, rest) = read_der_tlv(tbs)?;
        tbs = rest;
    }
    // validity: SEQUENCE { notBefore, notAfter }
    let (val_tag, val_body, mut rest) = read_der_tlv(tbs)?;
    if val_tag != 0x30 {
        bail!("invalid TLS certificate: missing validity");
    }
    let (nb_tag, nb_val, val_rest) = read_der_tlv(val_body)?;
    let (na_tag, na_val, _) = read_der_tlv(val_rest)?;
    let not_before = parse_x509_time(nb_tag, nb_val)?;
    let not_after = parse_x509_time(na_tag, na_val)?;

    // subject, subjectPublicKeyInfo
    for _ in 0..2 {
        let (_, _, next) = read_der_tlv(rest)?;
        rest = next;
    }
    // Skip optional issuerUniqueID [1] and subjectUniqueID [2]; look for extensions [3] (0xa3)
    let mut dns_names = Vec::new();
    while !rest.is_empty() {
        let (tag, body, next) = read_der_tlv(rest)?;
        rest = next;
        if tag != 0xa3 {
            continue;
        }
        let (exts_tag, mut exts, _) = read_der_tlv(body)?;
        if exts_tag != 0x30 {
            bail!("invalid TLS certificate: malformed extensions");
        }
        while !exts.is_empty() {
            let (ext_tag, ext_body, exts_next) = read_der_tlv(exts)?;
            exts = exts_next;
            if ext_tag != 0x30 {
                continue;
            }
            let (oid_tag, oid_val, mut ext_rest) = read_der_tlv(ext_body)?;
            if oid_tag != 0x06 || oid_val != SAN_OID {
                continue;
            }
            // Optional critical BOOLEAN
            if ext_rest.first() == Some(&0x01) {
                let (_, _, after_bool) = read_der_tlv(ext_rest)?;
                ext_rest = after_bool;
            }
            let (oct_tag, oct_val, _) = read_der_tlv(ext_rest)?;
            if oct_tag != 0x04 {
                bail!("invalid TLS certificate: malformed SAN extension");
            }
            let (san_tag, mut san_body, _) = read_der_tlv(oct_val)?;
            if san_tag != 0x30 {
                bail!("invalid TLS certificate: malformed SAN sequence");
            }
            while !san_body.is_empty() {
                let (name_tag, name_val, san_next) = read_der_tlv(san_body)?;
                san_body = san_next;
                // GeneralName::dNSName is [2] IMPLICIT IA5String (tag 0x82)
                if name_tag == 0x82
                    && let Ok(name) = std::str::from_utf8(name_val)
                {
                    dns_names.push(name.to_owned());
                }
            }
        }
    }
    Ok(ParsedLeafCert {
        not_before,
        not_after,
        dns_names,
    })
}

// Reading the public leaf must never change ACLs or open the other install's key.
#[cfg(any(feature = "prealpha", test))]
fn public_leaf(root: &Path, dns: &str) -> Result<ParsedLeafCert> {
    let (cert, _) = cert_paths(root, dns)?;
    let leaf = CertificateDer::from_pem_file(cert)?;
    let parsed = parse_leaf_cert(leaf.as_ref())?;
    if parsed.not_before > now() || !parsed.dns_names.iter().any(|name| name == dns) {
        bail!("certificate does not match this computer");
    }
    Ok(parsed)
}

#[cfg(feature = "prealpha")]
pub fn previously_certified(dns: &str) -> bool {
    // A private pre-alpha cache exists only after consent. It can be renewed
    // even after expiry. Only accept a current leaf from the published app.
    if directory().is_ok_and(|root| public_leaf(&root, dns).is_ok()) {
        return true;
    }
    AgentConfig::published_path().is_ok_and(|path| {
        path.parent().is_some_and(|dir| {
            public_leaf(&dir.join("tls"), dns).is_ok_and(|leaf| leaf.not_after > now())
        })
    })
}

fn load(cert: &Path, key: &Path, dns: &str) -> Result<(Arc<ServerConfig>, i64)> {
    private(cert, false)?;
    private(key, false)?;
    let chain = CertificateDer::pem_file_iter(cert)?.collect::<std::result::Result<Vec<_>, _>>()?;
    let leaf = chain.first().context("empty TLS certificate chain")?;
    let parsed = parse_leaf_cert(leaf.as_ref())?;
    let matches_name = parsed.dns_names.iter().any(|name| name == dns);
    if !matches_name || parsed.not_before > now() {
        bail!("TLS certificate is not valid for this MagicDNS name");
    }
    let expiry = parsed.not_after;
    if expiry <= now() {
        bail!("TLS certificate has expired");
    }
    let config =
        ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()?
            .with_no_client_auth()
            .with_single_cert(chain, PrivateKeyDer::from_pem_file(key)?)?;
    Ok((Arc::new(config), expiry))
}

pub fn inspect(config: &TailnetConfig, node: &Node) -> TlsState {
    if config.tls == TlsMode::Off {
        return TlsState {
            config: None,
            detail: "disabled; using HTTP".into(),
        };
    }
    let result = (|| {
        let root = directory()?;
        private(&root, true)?;
        let (cert, key) = cert_paths(&root, &node.dns_name)?;
        load(&cert, &key, &node.dns_name)
    })();
    match result {
        Ok((tls, _)) => TlsState {
            config: Some(tls),
            detail: "native HTTPS certificate available".into(),
        },
        Err(error) => TlsState {
            config: None,
            detail: format!("HTTP fallback: {error}; {CERT_HINT}"),
        },
    }
}

pub async fn prepare(config: &TailnetConfig, node: &Node, tailnet: &dyn Tailnet) -> TlsState {
    if config.tls == TlsMode::Off {
        return inspect(config, node);
    }
    let result = async {
        let root = directory()?;
        fs::create_dir_all(&root)?;
        private(&root, true)?;
        let (cert, key) = cert_paths(&root, &node.dns_name)?;
        let cached = load(&cert, &key, &node.dns_name).ok();
        if !needs_renewal(cached.as_ref().map(|(_, expiry)| *expiry), now()) {
            return Ok(cached.unwrap().0);
        }
        let staging = root.join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&staging)?;
        let cleanup = StagingDirectory(staging.clone());
        private(&staging, true)?;
        let issued = async {
            let (new_cert, new_key) = cert_paths(&staging, &node.dns_name)?;
            tailnet.cert(&node.dns_name, &new_cert, &new_key).await?;
            let (tls, _) = load(&new_cert, &new_key, &node.dns_name)?;
            fs::rename(new_cert, &cert)?;
            fs::rename(new_key, &key)?;
            Ok::<_, anyhow::Error>(tls)
        }
        .await;
        drop(cleanup);
        match (issued, cached) {
            (Ok(tls), _) => Ok(tls),
            (Err(error), Some((tls, _))) => {
                tracing::warn!(%error, "certificate renewal failed; retaining valid certificate");
                Ok(tls)
            }
            (Err(error), None) => Err(error),
        }
    }
    .await;
    match result {
        Ok(tls) => TlsState {
            config: Some(tls),
            detail: "native HTTPS active".into(),
        },
        Err(error) => TlsState {
            config: None,
            detail: format!("HTTP fallback: {error}; {CERT_HINT}"),
        },
    }
}

pub fn viewer_url(node: &Node, port: u16, tls: bool) -> Option<String> {
    if tls {
        Some(format!("https://{}:{port}/", node.dns_name))
    } else {
        crate::tailnet::urls(node, port).into_iter().next()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn certificate_loading_checks_identity_key_and_permissions() {
        let root = tempfile::tempdir().unwrap();
        let dns = "host.tail123.ts.net";
        let (cert, key) = cert_paths(root.path(), dns).unwrap();
        assert!(load(&cert, &key, dns).is_err());
        let issued = rcgen::generate_simple_self_signed(vec![dns.into()]).unwrap();
        fs::write(&cert, issued.cert.pem()).unwrap();
        assert!(public_leaf(root.path(), dns).unwrap().not_after > now());
        assert!(!key.exists());
        let other = "other.tail123.ts.net";
        fs::copy(&cert, cert_paths(root.path(), other).unwrap().0).unwrap();
        assert!(public_leaf(root.path(), other).is_err());
        fs::write(&key, issued.key_pair.serialize_pem()).unwrap();
        let (_, expiry) = load(&cert, &key, dns).unwrap();
        assert!(!needs_renewal(Some(expiry), now()));
        assert!(load(&cert, &key, "other.tail123.ts.net").is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&key).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        fs::write(&key, "invalid key").unwrap();
        assert!(load(&cert, &key, dns).is_err());
    }

    #[test]
    fn urls_follow_tls_mode() {
        let node = Node {
            dns_name: "host.tail123.ts.net".into(),
            ..Default::default()
        };
        assert_eq!(
            viewer_url(&node, 7337, true).as_deref(),
            Some("https://host.tail123.ts.net:7337/")
        );
        assert_eq!(
            viewer_url(&node, 7337, false).as_deref(),
            Some("http://host.tail123.ts.net:7337/")
        );
        assert_eq!(TailnetConfig::default().tls, TlsMode::Auto);
        assert!(toml::from_str::<TailnetConfig>("tls = 'invalid'").is_err());
        assert_eq!(
            toml::from_str::<TailnetConfig>("tls = 'off'").unwrap().tls,
            TlsMode::Off
        );
    }

    #[test]
    fn viewer_url_prefers_magic_dns_and_falls_back_to_one_tailnet_ip() {
        let mut node = Node {
            dns_name: "host.tail123.ts.net".into(),
            ips: vec![
                "100.64.1.2".parse().unwrap(),
                "fd7a:115c:a1e0::1".parse().unwrap(),
            ],
            ..Default::default()
        };
        assert_eq!(
            viewer_url(&node, 7337, false).as_deref(),
            Some("http://host.tail123.ts.net:7337/")
        );
        node.dns_name.clear();
        assert_eq!(
            viewer_url(&node, 7337, false).as_deref(),
            Some("http://100.64.1.2:7337/")
        );
    }

    #[test]
    fn certificate_paths_validate_dns_and_stay_private() {
        let root = Path::new("private-state").join("tls");
        let (cert, key) = cert_paths(&root, "host.tail123.ts.net").unwrap();
        assert_eq!(cert, root.join("host.tail123.ts.net.crt"));
        assert_eq!(key, root.join("host.tail123.ts.net.key"));
        for dns in [
            "",
            "../host.ts.net",
            "-host.ts.net",
            "host..ts.net",
            "host.ts.net/evil",
            "--help",
            "host.example.com",
            "host.ts.net\n",
        ] {
            assert!(cert_paths(&root, dns).is_err(), "{dns:?}");
        }
    }

    #[test]
    fn certificate_renewal_boundaries() {
        let now = 1_700_000_000;
        assert!(needs_renewal(None, now));
        assert!(needs_renewal(Some(now - 1), now));
        assert!(needs_renewal(Some(now), now));
        assert!(needs_renewal(Some(now + RENEW_BEFORE), now));
        assert!(!needs_renewal(Some(now + RENEW_BEFORE + 1), now));
    }
}
