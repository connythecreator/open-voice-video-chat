//! Read-only host firewall detection.
//!
//! A listening socket binds regardless of the firewall, so a pair that reaches
//! "hello accepted" can still stall because the peer's host drops the inbound
//! connection. This module answers one question without changing anything:
//! *would an inbound TCP connection to this port be allowed?*
//!
//! It never runs a command, opens a port, asks for root or edits a rule. It
//! reads the configuration a non-root user is allowed to read and reports
//! [`Verdict::Unknown`] when the live rules are unreadable. That is deliberate:
//! guessing `Allowed` from a missing file would hide the exact failure this
//! module exists to explain.
//!
//! Detection order is ufw, firewalld, nftables, then iptables. ufw and
//! firewalld are high-level managers that own the underlying netfilter rules,
//! so when one of them is active the low-level files are not treated as
//! independent evidence.

use std::collections::BTreeSet;
use std::path::Path;

use serde::{Deserialize, Serialize};

/// The port checked when a caller has no concrete listen port to check.
///
/// The app has no fixed default (nodes bind an ephemeral port unless the user
/// names one), so this is the port the LAN scripts use and the value a person
/// is most likely to need to allow.
pub const DEFAULT_PORT: u16 = 41000;

/// A firewall manager or the netfilter front end it writes rules into.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BackendKind {
    Ufw,
    Firewalld,
    Nftables,
    Iptables,
}

impl BackendKind {
    /// The stable lowercase name used in the JSON report and the human line.
    pub fn name(self) -> &'static str {
        match self {
            BackendKind::Ufw => "ufw",
            BackendKind::Firewalld => "firewalld",
            BackendKind::Nftables => "nftables",
            BackendKind::Iptables => "iptables",
        }
    }

    fn is_manager(self) -> bool {
        matches!(self, BackendKind::Ufw | BackendKind::Firewalld)
    }
}

/// Whether a backend is active, absent, or present but not verifiable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BackendStatus {
    Active,
    Inactive,
    Unknown,
}

impl BackendStatus {
    /// The stable lowercase word used in the human line.
    pub fn word(self) -> &'static str {
        match self {
            BackendStatus::Active => "active",
            BackendStatus::Inactive => "inactive",
            BackendStatus::Unknown => "unknown",
        }
    }
}

/// One backend's answer for the port being checked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackendState {
    pub backend: BackendKind,
    pub status: BackendStatus,
    /// `None` means the rules could not be read, never "assume allowed".
    pub port_allowed: Option<bool>,
    /// Human explanation for the status and the decision.
    pub detail: String,
    /// The one-line command that would allow the port, when a backend is
    /// active. This is text; it is never executed.
    pub command: Option<String>,
}

impl BackendState {
    fn new(
        backend: BackendKind,
        status: BackendStatus,
        port_allowed: Option<bool>,
        detail: impl Into<String>,
        command: Option<String>,
    ) -> Self {
        Self {
            backend,
            status,
            port_allowed,
            detail: detail.into(),
            command,
        }
    }
}

/// The overall answer for one port.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Verdict {
    /// Every active backend that could be read allows the port.
    Allowed,
    /// At least one active backend denies it.
    Blocked,
    /// A backend is active but its live rules could not be read.
    Unknown(String),
}

impl Verdict {
    /// The stable lowercase word used in the human line and the JSON.
    pub fn word(&self) -> &'static str {
        match self {
            Verdict::Allowed => "allowed",
            Verdict::Blocked => "blocked",
            Verdict::Unknown(_) => "unknown",
        }
    }

    /// Whether the daemon should warn before a peer tries to dial in.
    pub fn needs_warning(&self) -> bool {
        !matches!(self, Verdict::Allowed)
    }
}

/// The full report for one inbound TCP port.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FirewallReport {
    pub port: u16,
    pub backends: Vec<BackendState>,
    pub verdict: Verdict,
    /// One-line allow commands for every active backend. Empty when none is
    /// active, or when the port is already allowed.
    pub commands: Vec<String>,
}

impl FirewallReport {
    /// The stable one-line summary: `firewall: ufw active, port 41000 blocked`
    /// or `firewall: none detected`.
    pub fn summary_line(&self) -> String {
        let active: Vec<&BackendState> = self
            .backends
            .iter()
            .filter(|state| state.status == BackendStatus::Active)
            .collect();
        let (names, status) = if active.is_empty() {
            let names: Vec<&str> = self
                .backends
                .iter()
                .map(|state| state.backend.name())
                .collect();
            if names.is_empty() {
                return "firewall: none detected".to_string();
            }
            (names.join(", "), "inactive")
        } else {
            let names: Vec<&str> = active.iter().map(|state| state.backend.name()).collect();
            (names.join(", "), "active")
        };
        format!(
            "firewall: {names} {status}, port {} {}",
            self.port,
            self.verdict.word()
        )
    }

    /// The command text to include in a warning, or an empty string.
    pub fn commands_line(&self) -> String {
        self.commands.join(" ; ")
    }
}

/// Check the real host root (`/`).
pub fn check(port: u16) -> FirewallReport {
    check_in(Path::new("/"), port)
}

/// Check a filesystem root. Tests pass a fixture directory; production passes
/// `/`.
pub fn check_in(root: &Path, port: u16) -> FirewallReport {
    let discovered = [
        ufw_state(root, port),
        firewalld_state(root, port),
        nftables_state(root, port),
        iptables_state(root, port),
    ];
    let backends: Vec<BackendState> = discovered.into_iter().flatten().collect();

    let managers: Vec<&BackendState> = backends
        .iter()
        .filter(|state| state.backend.is_manager() && state.status == BackendStatus::Active)
        .collect();
    let considered: Vec<&BackendState> = if managers.is_empty() {
        backends
            .iter()
            .filter(|state| state.status == BackendStatus::Active)
            .collect()
    } else {
        managers
    };

    let mut unknown = Vec::new();
    let mut blocked = false;
    let mut allowed = false;
    for state in &considered {
        match state.port_allowed {
            Some(true) => allowed = true,
            Some(false) => blocked = true,
            None => unknown.push(state.detail.clone()),
        }
    }
    let verdict = if blocked {
        Verdict::Blocked
    } else if !unknown.is_empty() {
        Verdict::Unknown(unknown.join("; "))
    } else if allowed {
        Verdict::Allowed
    } else {
        // No backend was active or configured, so nothing is in the way.
        Verdict::Allowed
    };

    let commands = backends
        .iter()
        .filter(|state| state.status == BackendStatus::Active)
        .filter_map(|state| state.command.clone())
        .collect();

    FirewallReport {
        port,
        backends,
        verdict,
        commands,
    }
}

/// Every concrete (`!= 0`) TCP port named by a listen multiaddr list.
///
/// `/ip4/0.0.0.0/tcp/0` is an ephemeral bind and is skipped: the actual port is
/// only known after the node binds, and checking a random port would produce a
/// warning the user cannot act on.
pub fn concrete_tcp_ports(listen: &[String]) -> Vec<u16> {
    let mut ports = BTreeSet::new();
    for address in listen {
        let parts: Vec<&str> = address.split('/').collect();
        for window in parts.windows(2) {
            if window[0] == "tcp"
                && let Ok(port) = window[1].parse::<u16>()
                && port != 0
            {
                ports.insert(port);
            }
        }
    }
    ports.into_iter().collect()
}

/// Whether a firewalld-style port list (`80/tcp 41000/tcp`, `80,443/tcp`)
/// contains `port` for TCP.
pub fn parse_port_list(list: &str, port: u16) -> bool {
    list.split_whitespace().any(|entry| {
        let Some((ports, protocol)) = entry.split_once('/') else {
            return false;
        };
        if !protocol.eq_ignore_ascii_case("tcp") {
            return false;
        }
        ports.split(',').any(|value| {
            value
                .trim()
                .parse::<u16>()
                .is_ok_and(|candidate| candidate == port)
        })
    })
}

fn read(root: &Path, relative: &str) -> std::io::Result<String> {
    std::fs::read_to_string(root.join(relative))
}

fn present(root: &Path, relative: &str) -> bool {
    root.join(relative).exists()
}

// --- ufw -----------------------------------------------------------------

fn ufw_state(root: &Path, port: u16) -> Option<BackendState> {
    if !present(root, "etc/ufw/ufw.conf") {
        return None;
    }
    let command = Some(format!("sudo ufw allow {port}/tcp"));
    let config = match read(root, "etc/ufw/ufw.conf") {
        Ok(text) => text,
        Err(error) => {
            return Some(BackendState::new(
                BackendKind::Ufw,
                BackendStatus::Unknown,
                None,
                format!("ufw is present but ufw.conf is unreadable: {error}"),
                command,
            ));
        }
    };
    match parse_ufw_enabled(&config) {
        Some(false) => Some(BackendState::new(
            BackendKind::Ufw,
            BackendStatus::Inactive,
            None,
            "ufw is disabled",
            None,
        )),
        None => Some(BackendState::new(
            BackendKind::Ufw,
            BackendStatus::Unknown,
            None,
            "ufw.conf has no ENABLED line; the state is unknown",
            command,
        )),
        Some(true) => {
            let rules = match read(root, "etc/ufw/user.rules") {
                Ok(text) => text,
                Err(_) => {
                    return Some(BackendState::new(
                        BackendKind::Ufw,
                        BackendStatus::Active,
                        None,
                        "ufw is active; rules need root",
                        command,
                    ));
                }
            };
            let default_accept = read(root, "etc/default/ufw")
                .ok()
                .and_then(|text| parse_default_input_accept(&text))
                // ufw's documented default inbound policy is DROP, so a
                // missing policy file means deny, not unknown.
                .unwrap_or(false);
            let decision = ufw_port_decision(&rules, port);
            let allowed = Some(decision.unwrap_or(default_accept));
            let detail = match allowed {
                Some(true) => format!("ufw allows inbound TCP {port}"),
                Some(false) => {
                    format!("ufw is active and inbound TCP {port} is not allowed (default policy)")
                }
                None => "ufw is active but its default input policy is unreadable".to_string(),
            };
            Some(BackendState::new(
                BackendKind::Ufw,
                BackendStatus::Active,
                allowed,
                detail,
                command,
            ))
        }
    }
}

fn parse_ufw_enabled(text: &str) -> Option<bool> {
    for line in text.lines() {
        let line = line.trim();
        if let Some(value) = line.strip_prefix("ENABLED=") {
            return Some(value.trim().trim_matches('"').eq_ignore_ascii_case("yes"));
        }
    }
    None
}

fn parse_default_input_accept(text: &str) -> Option<bool> {
    for line in text.lines() {
        let line = line.trim();
        if let Some(value) = line.strip_prefix("DEFAULT_INPUT_POLICY=") {
            return Some(
                value
                    .trim()
                    .trim_matches('"')
                    .eq_ignore_ascii_case("ACCEPT"),
            );
        }
    }
    None
}

/// Decide a ufw user rule for one TCP port. `Some(true)` is an explicit
/// accept, `Some(false)` an explicit deny, `None` means no rule mentions it.
fn ufw_port_decision(rules: &str, port: u16) -> Option<bool> {
    let mut decision = None;
    for line in rules.lines() {
        if !line.contains("-p tcp") && !line.contains("tcp") {
            continue;
        }
        if dport_matches(line, port) {
            if line.contains("-j ACCEPT") {
                decision = Some(true);
            } else if line.contains("-j DROP") || line.contains("-j REJECT") {
                decision = Some(false);
            }
        }
    }
    decision
}

/// Whether an iptables/ufw rule line names `port` as its destination port.
fn dport_matches(line: &str, port: u16) -> bool {
    let tokens: Vec<&str> = line.split_whitespace().collect();
    for window in tokens.windows(2) {
        if window[0] == "--dport" {
            if window[1]
                .parse::<u16>()
                .is_ok_and(|candidate| candidate == port)
            {
                return true;
            }
            if let Some((start, end)) = window[1].split_once(':')
                && let (Ok(start), Ok(end)) = (start.parse::<u16>(), end.parse::<u16>())
                && (start..=end).contains(&port)
            {
                return true;
            }
        }
    }
    false
}

// --- firewalld -----------------------------------------------------------

fn firewalld_state(root: &Path, port: u16) -> Option<BackendState> {
    if !present(root, "etc/firewalld/firewalld.conf") {
        return None;
    }
    let command = Some(format!("sudo firewall-cmd --add-port={port}/tcp"));
    let config = match read(root, "etc/firewalld/firewalld.conf") {
        Ok(text) => text,
        Err(error) => {
            return Some(BackendState::new(
                BackendKind::Firewalld,
                BackendStatus::Unknown,
                None,
                format!("firewalld is present but firewalld.conf is unreadable: {error}"),
                command,
            ));
        }
    };
    let zone = firewalld_default_zone(&config).unwrap_or_else(|| "public".to_string());
    let zone_path = format!("etc/firewalld/zones/{zone}.xml");
    let zone_xml = match read(root, &zone_path) {
        Ok(text) => text,
        Err(_) => {
            return Some(BackendState::new(
                BackendKind::Firewalld,
                BackendStatus::Active,
                None,
                format!("firewalld is active; the {zone} zone rules need root"),
                command,
            ));
        }
    };
    let ports = firewalld_ports(&zone_xml);
    let allowed = parse_port_list(&ports, port);
    let detail = if allowed {
        format!("firewalld zone {zone} allows inbound TCP {port}")
    } else {
        format!("firewalld zone {zone} does not list inbound TCP {port}")
    };
    Some(BackendState::new(
        BackendKind::Firewalld,
        BackendStatus::Active,
        Some(allowed),
        detail,
        command,
    ))
}

fn firewalld_default_zone(config: &str) -> Option<String> {
    for line in config.lines() {
        let line = line.trim();
        if let Some(value) = line.strip_prefix("DefaultZone=") {
            let value = value.trim().trim_matches('"');
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }
    None
}

/// Collect `<port port="41000" protocol="tcp"/>` entries into a
/// `parse_port_list`-shaped string.
fn firewalld_ports(zone_xml: &str) -> String {
    let mut ports = Vec::new();
    for line in zone_xml.lines() {
        let Some(position) = line.find("port=\"") else {
            continue;
        };
        let rest = &line[position + "port=\"".len()..];
        let Some(end) = rest.find('"') else {
            continue;
        };
        let number = &rest[..end];
        let protocol = line
            .split("protocol=\"")
            .nth(1)
            .and_then(|tail| tail.split('"').next())
            .unwrap_or("tcp");
        ports.push(format!("{number}/{protocol}"));
    }
    ports.join(" ")
}

// --- nftables ------------------------------------------------------------

fn nftables_state(root: &Path, port: u16) -> Option<BackendState> {
    if !present(root, "etc/nftables.conf") {
        return None;
    }
    let command = Some(format!(
        "sudo nft add rule inet filter input tcp dport {port} accept"
    ));
    let text = match read(root, "etc/nftables.conf") {
        Ok(text) => text,
        Err(error) => {
            return Some(BackendState::new(
                BackendKind::Nftables,
                BackendStatus::Unknown,
                None,
                format!("nftables is present but nftables.conf is unreadable: {error}"),
                command,
            ));
        }
    };
    let (decision, policy_drop) = nftables_port_decision(&text, port);
    let allowed = decision.or(if policy_drop { Some(false) } else { None });
    let detail = match allowed {
        Some(true) => format!("nftables config accepts inbound TCP {port}"),
        Some(false) => format!("nftables config drops inbound TCP {port}"),
        None => format!(
            "nftables is configured but does not state a rule for TCP {port}; the live ruleset needs root"
        ),
    };
    Some(BackendState::new(
        BackendKind::Nftables,
        BackendStatus::Active,
        allowed,
        detail,
        command,
    ))
}

fn nftables_port_decision(text: &str, port: u16) -> (Option<bool>, bool) {
    let mut decision = None;
    let mut policy_drop = false;
    for line in text.lines() {
        let lower = line.to_ascii_lowercase();
        if lower.contains("policy drop") || lower.contains("policy reject") {
            policy_drop = true;
        }
        if !lower.contains("tcp") || !lower.contains("dport") {
            continue;
        }
        if !mentions_port(line, port) {
            continue;
        }
        if lower.contains("accept") {
            decision = Some(true);
        } else if lower.contains("drop") || lower.contains("reject") {
            decision = Some(false);
        }
    }
    (decision, policy_drop)
}

/// Whether a nft rule line mentions `port`, either bare or inside a set.
fn mentions_port(line: &str, port: u16) -> bool {
    let needle = port.to_string();
    line.split(|character: char| !character.is_ascii_digit() && character != ':')
        .filter(|token| !token.is_empty())
        .any(|token| {
            if let Some((start, end)) = token.split_once(':') {
                if let (Ok(start), Ok(end)) = (start.parse::<u16>(), end.parse::<u16>()) {
                    return (start..=end).contains(&port);
                }
            }
            token == needle
        })
}

// --- iptables ------------------------------------------------------------

const IPTABLES_RULES: [&str; 3] = [
    "etc/iptables/rules.v4",
    "etc/sysconfig/iptables",
    "etc/iptables.conf",
];

fn iptables_state(root: &Path, port: u16) -> Option<BackendState> {
    if !present(root, "etc/iptables") && !IPTABLES_RULES.iter().any(|path| present(root, path)) {
        return None;
    }
    let command = Some(format!(
        "sudo iptables -I INPUT -p tcp --dport {port} -j ACCEPT"
    ));
    let Some((path, text)) = IPTABLES_RULES
        .iter()
        .find_map(|path| read(root, path).ok().map(|text| (*path, text)))
    else {
        return Some(BackendState::new(
            BackendKind::Iptables,
            BackendStatus::Unknown,
            None,
            "iptables is configured; the rules file is unreadable and needs root",
            command,
        ));
    };
    let mut decision = None;
    let mut policy_drop = false;
    for line in text.lines() {
        if line.trim_start().starts_with(":INPUT") && line.contains("DROP") {
            policy_drop = true;
        }
        if !line.contains("-p tcp") || !dport_matches(line, port) {
            continue;
        }
        if line.contains("-j ACCEPT") {
            decision = Some(true);
        } else if line.contains("-j DROP") || line.contains("-j REJECT") {
            decision = Some(false);
        }
    }
    let allowed = decision.or(if policy_drop { Some(false) } else { None });
    let detail = match allowed {
        Some(true) => format!("iptables rules allow inbound TCP {port}"),
        Some(false) => format!("iptables rules drop inbound TCP {port}"),
        None => format!("iptables rules in {path} do not state a decision for TCP {port}"),
    };
    Some(BackendState::new(
        BackendKind::Iptables,
        BackendStatus::Active,
        allowed,
        detail,
        command,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn fixture(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("temp dir");
        for (path, contents) in files {
            let full = dir.path().join(path);
            if let Some(parent) = full.parent() {
                fs::create_dir_all(parent).expect("create parent");
            }
            fs::write(full, contents).expect("write fixture");
        }
        dir
    }

    fn backend(report: &FirewallReport, kind: BackendKind) -> &BackendState {
        report
            .backends
            .iter()
            .find(|state| state.backend == kind)
            .unwrap_or_else(|| panic!("no {kind:?} backend in {report:?}"))
    }

    #[test]
    fn ufw_active_with_the_port_allowed_is_allowed() {
        let root = fixture(&[
            ("etc/ufw/ufw.conf", "ENABLED=yes\n"),
            (
                "etc/ufw/user.rules",
                "*filter\n\
                 :ufw-user-input - [0:0]\n\
                 ### tuple ### allow tcp 41000 0.0.0.0/0 any 0.0.0.0/0 in\n\
                 -A ufw-user-input -p tcp --dport 41000 -j ACCEPT\n\
                 COMMIT\n",
            ),
        ]);
        let report = check_in(root.path(), 41000);
        assert_eq!(report.verdict, Verdict::Allowed, "{report:?}");
        assert_eq!(backend(&report, BackendKind::Ufw).port_allowed, Some(true));
        assert_eq!(report.commands, vec!["sudo ufw allow 41000/tcp"]);
    }

    #[test]
    fn ufw_active_without_the_port_is_blocked() {
        let root = fixture(&[
            ("etc/ufw/ufw.conf", "ENABLED=yes\n"),
            (
                "etc/ufw/user.rules",
                "-A ufw-user-input -p tcp --dport 22 -j ACCEPT\n",
            ),
        ]);
        let report = check_in(root.path(), 41000);
        assert_eq!(report.verdict, Verdict::Blocked, "{report:?}");
        assert_eq!(backend(&report, BackendKind::Ufw).port_allowed, Some(false));
        assert_eq!(
            report.summary_line(),
            "firewall: ufw active, port 41000 blocked"
        );
    }

    #[test]
    fn ufw_inactive_is_not_a_blocker() {
        let root = fixture(&[("etc/ufw/ufw.conf", "ENABLED=no\n")]);
        let report = check_in(root.path(), 41000);
        assert_eq!(report.verdict, Verdict::Allowed, "{report:?}");
        assert_eq!(
            backend(&report, BackendKind::Ufw).status,
            BackendStatus::Inactive
        );
        assert!(report.commands.is_empty());
        assert_eq!(
            report.summary_line(),
            "firewall: ufw inactive, port 41000 allowed"
        );
    }

    #[test]
    fn ufw_active_without_readable_rules_is_unknown() {
        let root = fixture(&[("etc/ufw/ufw.conf", "ENABLED=yes\n")]);
        let report = check_in(root.path(), 41000);
        match &report.verdict {
            Verdict::Unknown(message) => assert!(message.contains("need root"), "{message}"),
            other => panic!("expected Unknown, got {other:?}"),
        }
        assert_eq!(backend(&report, BackendKind::Ufw).port_allowed, None);
        assert_eq!(
            report.summary_line(),
            "firewall: ufw active, port 41000 unknown"
        );
    }

    #[test]
    fn firewalld_port_list_contains_the_port() {
        assert!(parse_port_list("80/tcp 41000/tcp", 41000));
        assert!(!parse_port_list("80/tcp 443/tcp", 41000));
        assert!(parse_port_list("80,41000/tcp", 41000));
        assert!(!parse_port_list("41000/udp", 41000));
    }

    #[test]
    fn firewalld_zone_xml_allows_the_listed_port() {
        let root = fixture(&[
            ("etc/firewalld/firewalld.conf", "DefaultZone=public\n"),
            (
                "etc/firewalld/zones/public.xml",
                "<zone>\n  <port port=\"41000\" protocol=\"tcp\"/>\n</zone>\n",
            ),
        ]);
        let report = check_in(root.path(), 41000);
        assert_eq!(report.verdict, Verdict::Allowed, "{report:?}");
        assert_eq!(
            report.commands,
            vec!["sudo firewall-cmd --add-port=41000/tcp"]
        );
    }

    #[test]
    fn firewalld_zone_xml_without_the_port_is_blocked() {
        let root = fixture(&[
            ("etc/firewalld/firewalld.conf", "DefaultZone=public\n"),
            (
                "etc/firewalld/zones/public.xml",
                "<zone>\n  <port port=\"80\" protocol=\"tcp\"/>\n</zone>\n",
            ),
        ]);
        let report = check_in(root.path(), 41000);
        assert_eq!(report.verdict, Verdict::Blocked, "{report:?}");
    }

    #[test]
    fn no_backend_anywhere_reports_none_detected_and_allows() {
        let root = tempfile::tempdir().expect("temp dir");
        let report = check_in(root.path(), 41000);
        assert_eq!(report.verdict, Verdict::Allowed);
        assert!(report.backends.is_empty());
        assert!(report.commands.is_empty());
        assert_eq!(report.summary_line(), "firewall: none detected");
    }

    #[test]
    fn nftables_with_a_policy_drop_and_no_rule_is_blocked() {
        let root = fixture(&[(
            "etc/nftables.conf",
            "flush ruleset\ntable inet filter {\n  chain input {\n    policy drop;\n  }\n}\n",
        )]);
        let report = check_in(root.path(), 41000);
        assert_eq!(report.verdict, Verdict::Blocked, "{report:?}");
    }

    #[test]
    fn nftables_with_an_accept_rule_is_allowed() {
        let root = fixture(&[(
            "etc/nftables.conf",
            "table inet filter {\n  chain input {\n    tcp dport 41000 accept\n  }\n}\n",
        )]);
        let report = check_in(root.path(), 41000);
        assert_eq!(report.verdict, Verdict::Allowed, "{report:?}");
    }

    #[test]
    fn iptables_rules_file_with_an_accept_is_allowed() {
        let root = fixture(&[(
            "etc/iptables/rules.v4",
            "*filter\n:INPUT DROP [0:0]\n-A INPUT -p tcp --dport 41000 -j ACCEPT\nCOMMIT\n",
        )]);
        let report = check_in(root.path(), 41000);
        assert_eq!(report.verdict, Verdict::Allowed, "{report:?}");
        assert_eq!(
            report.commands,
            vec!["sudo iptables -I INPUT -p tcp --dport 41000 -j ACCEPT"]
        );
    }

    #[test]
    fn concrete_tcp_ports_skips_ephemeral_and_deduplicates() {
        let listen = vec![
            "/ip4/0.0.0.0/tcp/0".to_string(),
            "/ip4/0.0.0.0/tcp/41000".to_string(),
            "/ip4/192.0.2.5/tcp/41000".to_string(),
        ];
        assert_eq!(concrete_tcp_ports(&listen), vec![41000]);
        assert!(concrete_tcp_ports(&["/ip4/0.0.0.0/tcp/0".to_string()]).is_empty());
    }

    #[test]
    fn a_manager_owns_the_low_level_rules() {
        // ufw allows the port; an unrelated persisted iptables policy drops it.
        // ufw writes the iptables rules, so the low-level file must not turn a
        // working ufw setup into a false Blocked.
        let root = fixture(&[
            ("etc/ufw/ufw.conf", "ENABLED=yes\n"),
            (
                "etc/ufw/user.rules",
                "-A ufw-user-input -p tcp --dport 41000 -j ACCEPT\n",
            ),
            (
                "etc/iptables/rules.v4",
                "*filter\n:INPUT DROP [0:0]\nCOMMIT\n",
            ),
        ]);
        let report = check_in(root.path(), 41000);
        assert_eq!(report.verdict, Verdict::Allowed, "{report:?}");
    }
}
