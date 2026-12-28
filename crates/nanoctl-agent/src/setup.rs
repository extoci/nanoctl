use crate::{
    config::{TailnetConfig, TlsMode},
    setup_protocol::{Account, Https, Status},
    tailnet::{CliTailnet, parse_status},
    tls,
};
use serde_json::Value;

fn inspect(value: Value) -> Option<(Account, crate::tailnet::Node, bool)> {
    let domains = value
        .get("CertDomains")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let node = parse_status(value).ok()?;
    if node.owner.trim().is_empty() {
        return None;
    }
    let https = domains
        .iter()
        .any(|name| name.as_str() == Some(&node.dns_name));
    let account = Account {
        login: node.owner.clone(),
        dns: node.dns_name.clone(),
    };
    Some((account, node, https))
}

pub async fn check(config: &TailnetConfig, consent: Option<Account>) -> Status {
    check_account(config, |account| consent.as_ref() == Some(account)).await
}

pub async fn check_account(
    config: &TailnetConfig,
    authorized: impl FnOnce(&Account) -> bool,
) -> Status {
    let Ok(cli) = CliTailnet::discover(config) else {
        return Status::Missing;
    };
    let Ok(value) = cli.local_status().await else {
        return Status::Unavailable;
    };
    if value["BackendState"] == "NeedsLogin" {
        return Status::SignedOut;
    }
    let Some((account, node, enabled)) = inspect(value) else {
        return Status::Unavailable;
    };
    let https = if config.tls == TlsMode::Off || tls::validate_dns_name(&account.dns).is_err() {
        Https::Blocked
    } else if !enabled {
        Https::Disabled
    } else if !authorized(&account) {
        // Only prepare a key after confirming the account and consent.
        Https::Available
    } else if tls::prepare(config, &node, &cli).await.config.is_some() {
        Https::Ready
    } else {
        Https::Failed
    };
    Status::Connected(account, https)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_the_local_personal_node_can_authorize_its_own_name() {
        let mut value = serde_json::json!({
            "BackendState":"Running",
            "Self":{"UserID":2,"DNSName":"desk.example.ts.net.","TailscaleIPs":["100.64.1.1"]},
            "User":{"1":{"LoginName":"other@example.com"},"2":{"LoginName":"me@example.com"}},
            "CertDomains":["other.example.ts.net"]
        });
        let (account, _, enabled) = inspect(value.clone()).unwrap();
        assert_eq!(account.login, "me@example.com");
        assert!(!enabled);
        value["CertDomains"][0] = account.dns.into();
        assert!(inspect(value.clone()).unwrap().2);
        value["Self"]["Tags"] = serde_json::json!(["tag:server"]);
        assert!(inspect(value).is_none());
    }
}
