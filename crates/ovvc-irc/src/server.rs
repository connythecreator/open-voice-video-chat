//! The TCP listener.
//!
//! Loopback plaintext only in this build. The config rejects a non-loopback
//! bind before this module runs, so there is no path that serves cleartext on a
//! public interface by accident.

use std::sync::Arc;

use anyhow::{Context, Result};
use tokio::net::TcpListener;

use crate::gateway::Gateway;
use crate::session::Session;

pub async fn serve(gateway: Arc<Gateway>) -> Result<()> {
    let bind = gateway.config.bind;
    let listener = TcpListener::bind(bind)
        .await
        .with_context(|| format!("binding the IRC gateway to {bind}"))?;
    eprintln!(
        "ovvc-irc: listening on {} ({} guild(s), {} channel(s)); SASL {}",
        listener.local_addr()?,
        gateway.guilds.len(),
        gateway.channels.len(),
        if gateway.tokens.is_empty() {
            "not configured"
        } else {
            "required"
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
                let id = next_id;
                tokio::spawn(async move {
                    if let Err(error) = Session::new(gateway, id).run(stream).await {
                        eprintln!("ovvc-irc: session {id} from {peer} ended: {error:#}");
                    }
                });
            }
        }
    }
}
