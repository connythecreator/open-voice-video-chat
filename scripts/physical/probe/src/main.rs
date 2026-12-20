//! One-shot IPC probe used by the physical two-machine harness.
//!
//! The CLI prints the audio counters but not `key_confirmed`, and the harness
//! must assert it. This binary attaches to an already-running daemon over its
//! Unix socket, resolves a commune and channel by name, and prints the call
//! roster plus the `VoiceAudioStats` fields the harness checks. With `--wait`
//! it polls until the sealed-playback predicate holds, then exits 0; on timeout
//! it prints the last sample and exits 3.
//!
//! `--join-invite-file` is the other mode: read a signed invite from a file
//! and join with an explicit listen address, so the laptop's control port is
//! fixed too. The invite never appears on a command line or in a log.
//!
//! It never starts a daemon and never touches the user's profile: the caller
//! names the socket and the guild explicitly.

use std::fs;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use ovvc_core::{ChannelId, GuildId};
use ovvc_ipc::{DaemonClient, Endpoint, NetworkOptionsDto, Op, Reply};

struct Args {
    socket: String,
    guild: Option<String>,
    channel: Option<String>,
    side: String,
    wait: Option<Duration>,
    min_rms: f64,
    require_members: usize,
    join_invite_file: Option<String>,
    listen: Option<String>,
}

fn parse_args() -> Result<Args, String> {
    let mut args = std::env::args().skip(1);
    let mut socket = None;
    let mut guild = None;
    let mut channel = None;
    let mut side = "local".to_string();
    let mut wait = None;
    let mut min_rms = 100.0;
    let mut require_members = 2;
    let mut join_invite_file = None;
    let mut listen = None;
    while let Some(arg) = args.next() {
        let mut value = |name: &str| args.next().ok_or_else(|| format!("{name} needs a value"));
        match arg.as_str() {
            "--socket" => socket = Some(value("--socket")?),
            "--guild" => guild = Some(value("--guild")?),
            "--channel" => channel = Some(value("--channel")?),
            "--side" => side = value("--side")?,
            "--wait" => {
                let secs: u64 = value("--wait")?
                    .parse()
                    .map_err(|_| "--wait needs whole seconds".to_string())?;
                wait = Some(Duration::from_secs(secs));
            }
            "--min-rms" => {
                min_rms = value("--min-rms")?
                    .parse()
                    .map_err(|_| "--min-rms needs a number".to_string())?
            }
            "--require-members" => {
                require_members = value("--require-members")?
                    .parse()
                    .map_err(|_| "--require-members needs a number".to_string())?
            }
            "--join-invite-file" => join_invite_file = Some(value("--join-invite-file")?),
            "--listen" => listen = Some(value("--listen")?),
            other => return Err(format!("unknown argument {other:?}")),
        }
    }
    if join_invite_file.is_some() {
        if listen.is_none() {
            return Err("--join-invite-file needs --listen".to_string());
        }
    } else {
        if guild.is_none() {
            return Err("--guild is required".to_string());
        }
        if channel.is_none() {
            return Err("--channel is required".to_string());
        }
    }
    Ok(Args {
        socket: socket.ok_or("--socket is required")?,
        guild,
        channel,
        side,
        wait,
        min_rms,
        require_members,
        join_invite_file,
        listen,
    })
}

fn field<T>(reply: Reply, want: &str, pick: impl FnOnce(Reply) -> Option<T>) -> Result<T, String> {
    pick(reply).ok_or_else(|| format!("expected {want} from the daemon"))
}

async fn resolve_guild(client: &DaemonClient, needle: &str) -> Result<GuildId, String> {
    let reply = client
        .call(Op::ListGuilds)
        .await
        .map_err(|error| format!("ListGuilds: {error}"))?;
    let guilds = field(reply, "Guilds", |reply| match reply {
        Reply::Guilds(guilds) => Some(guilds),
        _ => None,
    })?;
    guilds
        .iter()
        .find(|guild| guild.name == needle)
        .map(|guild| guild.id)
        .ok_or_else(|| format!("no commune named {needle:?}"))
}

async fn resolve_channel(
    client: &DaemonClient,
    guild_id: GuildId,
    needle: &str,
) -> Result<ChannelId, String> {
    let reply = client
        .call(Op::ListChannels { guild_id })
        .await
        .map_err(|error| format!("ListChannels: {error}"))?;
    let channels = field(reply, "Channels", |reply| match reply {
        Reply::Channels(channels) => Some(channels),
        _ => None,
    })?;
    let mut matches = channels.iter().filter(|channel| channel.name == needle);
    let found = matches
        .next()
        .ok_or_else(|| format!("no channel named {needle:?}"))?;
    if matches.next().is_some() {
        return Err(format!("more than one channel named {needle:?}"));
    }
    Ok(found.id)
}

#[derive(Default)]
struct Sample {
    members: usize,
    transport: Option<String>,
    e2ee: Option<bool>,
    key_confirmed: Option<bool>,
    epoch: Option<u32>,
    e2ee_errors: Option<u64>,
    peers: Option<usize>,
    played: Option<u64>,
    peak: Option<i16>,
    rms: Option<f32>,
    backend: Option<String>,
}

impl Sample {
    fn sealed(&self, min_rms: f64, require_members: usize) -> bool {
        self.members >= require_members
            && self.transport.as_deref() == Some("webrtc")
            && self.e2ee == Some(true)
            && self.key_confirmed == Some(true)
            && self.e2ee_errors == Some(0)
            && self.epoch.is_some_and(|epoch| epoch >= 1)
            && self.played.is_some_and(|played| played > 0)
            && self.rms.is_some_and(|rms| f64::from(rms) > min_rms)
    }

    fn print(&self, args: &Args, ok: bool) {
        let text = |value: &Option<String>| value.clone().unwrap_or_else(|| "none".to_string());
        let number =
            |value: Option<u64>| value.map_or_else(|| "none".to_string(), |v| v.to_string());
        println!("side={}", args.side);
        println!("members={}", self.members);
        println!("transport={}", text(&self.transport));
        println!(
            "e2ee={}",
            self.e2ee
                .map_or_else(|| "none".to_string(), |v| v.to_string())
        );
        println!(
            "key_confirmed={}",
            self.key_confirmed
                .map_or_else(|| "none".to_string(), |v| v.to_string())
        );
        println!(
            "epoch={}",
            self.epoch
                .map_or_else(|| "none".to_string(), |v| v.to_string())
        );
        println!("e2ee_errors={}", number(self.e2ee_errors));
        println!(
            "peers={}",
            self.peers
                .map_or_else(|| "none".to_string(), |v| v.to_string())
        );
        println!("played={}", number(self.played));
        println!(
            "peak={}",
            self.peak
                .map_or_else(|| "none".to_string(), |v| v.to_string())
        );
        println!(
            "rms={}",
            self.rms
                .map_or_else(|| "none".to_string(), |v| format!("{v:.3}"))
        );
        println!("backend={}", text(&self.backend));
        println!("ok={ok}");
    }
}

async fn sample(
    client: &DaemonClient,
    guild_id: GuildId,
    channel_id: ChannelId,
) -> Result<Sample, String> {
    let mut sample = Sample::default();
    let reply = client
        .call(Op::VoiceSnapshot {
            guild_id,
            channel_id,
        })
        .await
        .map_err(|error| format!("VoiceSnapshot: {error}"))?;
    if let Reply::Voice(Some(snapshot)) = reply {
        sample.members = snapshot.members.len();
    }
    let reply = client
        .call(Op::VoiceAudio {
            guild_id,
            channel_id,
        })
        .await
        .map_err(|error| format!("VoiceAudio: {error}"))?;
    if let Reply::VoiceAudio(Some(stats)) = reply {
        sample.transport = Some(stats.transport);
        sample.e2ee = Some(stats.e2ee);
        sample.key_confirmed = Some(stats.key_confirmed);
        sample.epoch = Some(stats.epoch);
        sample.e2ee_errors = Some(stats.e2ee_errors);
        sample.peers = Some(stats.peers);
        sample.played = Some(stats.played);
        sample.peak = Some(stats.peak);
        sample.rms = Some(stats.rms);
        sample.backend = Some(stats.backend);
    }
    Ok(sample)
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(args) => args,
        Err(error) => {
            eprintln!("probe: {error}");
            return ExitCode::from(2);
        }
    };
    let client = DaemonClient::new(Endpoint::unix(&args.socket));
    if let Err(error) = client.wait_connected(Duration::from_secs(10)).await {
        eprintln!("probe: connecting to {}: {error}", args.socket);
        return ExitCode::from(2);
    }

    if let Some(path) = &args.join_invite_file {
        let invite = match fs::read_to_string(path) {
            Ok(invite) => invite.trim().to_string(),
            Err(error) => {
                eprintln!("probe: reading {path}: {error}");
                return ExitCode::from(2);
            }
        };
        let options = NetworkOptionsDto {
            listen: vec![args.listen.clone().unwrap_or_default()],
            ..NetworkOptionsDto::default()
        };
        match client.call(Op::JoinGuild { invite, options }).await {
            Ok(Reply::Guild(Some(guild))) => {
                println!("joined={}", guild.id);
                return ExitCode::SUCCESS;
            }
            Ok(other) => {
                eprintln!("probe: unexpected join reply: {other:?}");
                return ExitCode::from(2);
            }
            Err(error) => {
                eprintln!("probe: join: {error}");
                return ExitCode::from(2);
            }
        }
    }

    let guild_name = args.guild.as_deref().unwrap_or_default();
    let channel_name = args.channel.as_deref().unwrap_or_default();
    let guild_id = match resolve_guild(&client, guild_name).await {
        Ok(id) => id,
        Err(error) => {
            eprintln!("probe: {error}");
            return ExitCode::from(2);
        }
    };
    let channel_id = match resolve_channel(&client, guild_id, channel_name).await {
        Ok(id) => id,
        Err(error) => {
            eprintln!("probe: {error}");
            return ExitCode::from(2);
        }
    };

    let Some(wait) = args.wait else {
        match sample(&client, guild_id, channel_id).await {
            Ok(sample) => {
                let ok = sample.sealed(args.min_rms, args.require_members);
                sample.print(&args, ok);
                return if ok {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::from(3)
                };
            }
            Err(error) => {
                eprintln!("probe: {error}");
                return ExitCode::from(2);
            }
        }
    };

    let deadline = Instant::now() + wait;
    let mut last = Sample::default();
    loop {
        match sample(&client, guild_id, channel_id).await {
            Ok(sample) => last = sample,
            Err(error) => eprintln!("probe: {error}"),
        }
        if last.sealed(args.min_rms, args.require_members) {
            last.print(&args, true);
            return ExitCode::SUCCESS;
        }
        if Instant::now() >= deadline {
            last.print(&args, false);
            return ExitCode::from(3);
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}
