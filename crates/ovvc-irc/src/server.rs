//! The TCP listener.
//!
//! Loopback defaults to plaintext. When `tls_cert` and `tls_key` are
//! configured the listener terminates TLS with rustls; the config refuses a
//! non-loopback bind without both files and a token file, so cleartext is never
//! served on a public interface by accident.

use std::fs::File;
use std::io::BufReader;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::crypto::ring;

use crate::gateway::Gateway;
use crate::session::Session;

pub async fn serve(gateway: Arc<Gateway>) -> Result<()> {
    let bind = gateway.config.bind;
    let acceptor = match (&gateway.config.tls_cert, &gateway.config.tls_key) {
        (Some(cert), Some(key)) => Some(TlsAcceptor::from(load_tls(cert, key)?)),
        _ => None,
    };
    let listener = TcpListener::bind(bind)
        .await
        .with_context(|| format!("binding the IRC gateway to {bind}"))?;
    eprintln!(
        "ovvc-irc: listening on {} ({} guild(s), {} channel(s)); SASL {}; {}",
        listener.local_addr()?,
        gateway.guilds.len(),
        gateway.channels.len(),
        if gateway.tokens.is_empty() {
            "not configured"
        } else {
            "required"
        },
        if acceptor.is_some() {
            "TLS"
        } else {
            "plaintext"
        }
    );

    let shutdown = tokio::signal::ctrl_c();
    tokio::pin!(shutdown);
    let mut next_id = 0u64;
    loop {
        tokio::select! {
            _ = &mut shutdown => {
                eprintln!("ovvc-irc: shutting down");
                return Ok(());
            }
            accepted = listener.accept() => {
                let (stream, peer) = accepted?;
                next_id = next_id.wrapping_add(1);
                let gateway = gateway.clone();
                let acceptor = acceptor.clone();
                let id = next_id;
                tokio::spawn(async move {
                    let result = match acceptor {
                        Some(acceptor) => match acceptor.accept(stream).await {
                            Ok(tls) => Session::new(gateway, id).run(Box::new(tls)).await,
                            Err(error) => Err(error).context("TLS handshake"),
                        },
                        None => Session::new(gateway, id).run(Box::new(stream)).await,
                    };
                    if let Err(error) = result {
                        eprintln!("ovvc-irc: session {id} from {peer} ended: {error:#}");
                    }
                });
            }
        }
    }
}

/// Load a PEM certificate chain and private key into a rustls server config.
///
/// The ring provider matches the rustls tree already locked in the workspace;
/// the defaults would pull in aws-lc-rs instead.
fn load_tls(cert_path: &Path, key_path: &Path) -> Result<Arc<ServerConfig>> {
    let cert_file = File::open(cert_path)
        .with_context(|| format!("opening TLS certificate {}", cert_path.display()))?;
    let certs = rustls_pemfile::certs(&mut BufReader::new(cert_file))
        .collect::<std::result::Result<Vec<_>, _>>()
        .with_context(|| format!("parsing TLS certificate {}", cert_path.display()))?;
    if certs.is_empty() {
        bail!(
            "TLS certificate {} contains no certificates",
            cert_path.display()
        );
    }

    let key_file =
        File::open(key_path).with_context(|| format!("opening TLS key {}", key_path.display()))?;
    let key = rustls_pemfile::private_key(&mut BufReader::new(key_file))
        .with_context(|| format!("parsing TLS key {}", key_path.display()))?
        .with_context(|| format!("TLS key {} contains no private key", key_path.display()))?;

    // The locked rustls tree is ring-only, so name that provider directly
    // instead of relying on feature unification to pick it globally.
    #[allow(deprecated)]
    let provider = ring::default_provider();
    let config = ServerConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .context("configuring TLS protocol versions")?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .with_context(|| {
            format!(
                "loading the TLS certificate {} and key {}",
                cert_path.display(),
                key_path.display()
            )
        })?;
    Ok(Arc::new(config))
}
