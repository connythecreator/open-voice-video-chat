//! The bridge between egui's synchronous frame loop and the async daemon
//! client. A background thread owns the tokio runtime; the UI exchanges plain
//! messages with it and never blocks on the socket.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use ovvc_ipc::{DaemonClient, Op};

use crate::state::{Message, RequestTag};

enum Command {
    Call { op: Op, tag: RequestTag },
}

pub struct Bridge {
    commands: tokio::sync::mpsc::UnboundedSender<Command>,
    inbox: tokio::sync::mpsc::UnboundedReceiver<Message>,
}

impl Bridge {
    /// Start the daemon client on its own runtime and thread.
    ///
    /// `ctx` is used only to wake egui when a reply or event arrives.
    pub fn start(socket: PathBuf, ctx: egui::Context) -> Self {
        let (commands, command_rx) = tokio::sync::mpsc::unbounded_channel();
        let (message_tx, inbox) = tokio::sync::mpsc::unbounded_channel();
        let spawned = std::thread::Builder::new()
            .name("ovvc-gui-bridge".to_string())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        let _ = message_tx.send(Message::BridgeError(format!(
                            "could not start the daemon client runtime: {error}"
                        )));
                        ctx.request_repaint();
                        return;
                    }
                };
                runtime.block_on(supervisor(socket, command_rx, message_tx, ctx));
            });
        if let Err(error) = spawned {
            // The thread could not start; the UI will simply stay offline.
            eprintln!("ovvc-gui: could not start bridge thread: {error}");
        }
        Self { commands, inbox }
    }

    pub fn send(&self, op: Op, tag: RequestTag) {
        let _ = self.commands.send(Command::Call { op, tag });
    }

    /// Drain every message that arrived since the last frame.
    pub fn poll(&mut self) -> Vec<Message> {
        let mut messages = Vec::new();
        while let Ok(message) = self.inbox.try_recv() {
            messages.push(message);
        }
        messages
    }
}

async fn supervisor(
    socket: PathBuf,
    mut commands: tokio::sync::mpsc::UnboundedReceiver<Command>,
    messages: tokio::sync::mpsc::UnboundedSender<Message>,
    ctx: egui::Context,
) {
    let client = Arc::new(DaemonClient::new(socket));
    let mut events = client.subscribe();
    let mut ticker = tokio::time::interval(Duration::from_millis(750));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            command = commands.recv() => {
                let Some(Command::Call { op, tag }) = command else {
                    return;
                };
                let client = Arc::clone(&client);
                let messages = messages.clone();
                let ctx = ctx.clone();
                tokio::spawn(async move {
                    let result = client.call(op).await;
                    let _ = messages.send(Message::Reply { tag, result });
                    ctx.request_repaint();
                });
            }
            event = events.recv() => {
                match event {
                    Ok(event) => {
                        let _ = messages.send(Message::Event(event));
                        ctx.request_repaint();
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                }
            }
            _ = ticker.tick() => {
                let _ = messages.send(Message::DaemonState(client.state()));
                ctx.request_repaint();
            }
        }
    }
}
