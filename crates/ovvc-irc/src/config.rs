//! `irc.toml`: the gateway's only configuration surface.
//!
//! Defaults are deliberately loopback-only and unauthenticated, because a
//! loopback listener is already protected by the kernel's peer credentials and
//! the daemon identity. Any non-loopback bind must carry a TLS certificate and
//! a token file; the listener refuses it without both.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Address to listen on. Loopback by default.
    pub bind: SocketAddr,
    /// PEM certificate chain. Required for a non-loopback bind.
    pub tls_cert: Option<PathBuf>,
    /// PEM private key. Required for a non-loopback bind.
    pub tls_key: Option<PathBuf>,
    /// Guild names or id prefixes this instance may expose. An empty list
    /// exposes every non-DM guild the author belongs to. A DM guild is only
    /// exposed when it is named here explicitly.
    pub allowed_guilds: Vec<String>,
    /// One token per line, optionally `label:token`. Blank lines and lines
    /// starting with `#` are ignored. Without a file, a loopback listener does
    /// not require SASL.
    pub token_file: Option<PathBuf>,
    /// `005 NETWORK=` value and the prefix used in server-originated lines.
    pub network_name: String,
    /// Concurrent authenticated sessions allowed per token.
    pub max_sessions_per_token: usize,
    /// PRIVMSG lines accepted per session and per token in one minute.
    pub privmsg_per_minute: usize,
    /// TAGMSG lines accepted per session and per token in one minute.
    pub tagmsg_per_minute: usize,
    /// JOIN lines accepted per session and per token in one minute.
    pub join_per_minute: usize,
    /// Number of messages returned for CHATHISTORY LATEST and JOIN.
    pub history_limit: usize,
    /// How many recent messages a forward/range CHATHISTORY scan may inspect.
    /// `ovvc-remote` has no forward page, so `AFTER` and `BETWEEN` are bounded
    /// by this window.
    pub history_scan_limit: usize,
    /// Optional MOTD line, repeated by the gateway's `372` replies.
    pub motd: Vec<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            bind: SocketAddr::from(([127, 0, 0, 1], 6667)),
            tls_cert: None,
            tls_key: None,
            allowed_guilds: Vec::new(),
            token_file: None,
            network_name: "ovvc".to_string(),
            max_sessions_per_token: 8,
            privmsg_per_minute: 30,
            tagmsg_per_minute: 60,
            join_per_minute: 20,
            history_limit: 100,
            history_scan_limit: 1000,
            motd: Vec::new(),
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading IRC gateway config {}", path.display()))?;
        let config: Self = toml::from_str(&text)
            .with_context(|| format!("parsing IRC gateway config {}", path.display()))?;
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<()> {
        if self.network_name.trim().is_empty() {
            bail!("network_name must not be empty");
        }
        if self.max_sessions_per_token == 0 {
            bail!("max_sessions_per_token must be at least 1");
        }
        if self.privmsg_per_minute == 0 || self.tagmsg_per_minute == 0 || self.join_per_minute == 0
        {
            bail!("rate limits must be at least 1 per minute");
        }
        if self.history_limit == 0 {
            bail!("history_limit must be at least 1");
        }
        if self.history_scan_limit < self.history_limit {
            bail!("history_scan_limit must be at least history_limit");
        }
        match (&self.tls_cert, &self.tls_key) {
            (Some(_), None) | (None, Some(_)) => {
                bail!("tls_cert and tls_key must be configured together")
            }
            _ => {}
        }

        if !self.bind.ip().is_loopback() {
            if self.tls_cert.is_none() || self.tls_key.is_none() {
                bail!(
                    "non-loopback bind {} requires both tls_cert and tls_key, and a token_file",
                    self.bind
                );
            }
            if self.token_file.is_none() {
                bail!(
                    "non-loopback bind {} requires a token_file for SASL PLAIN",
                    self.bind
                );
            }
        }

        // A TLS listener without SASL would authenticate nobody while exposing
        // the gateway beyond the kernel's loopback peer check.
        if self.tls_cert.is_some() && self.token_file.is_none() {
            bail!(
                "tls_cert and tls_key require a token_file; refusing to offer a TLS listener \
                 without SASL PLAIN"
            );
        }
        Ok(())
    }
}
