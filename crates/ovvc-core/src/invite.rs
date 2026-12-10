use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};

use crate::error::{CoreError, Result};
use crate::identity::Identity;
use crate::model::{AuthorId, GuildId, decode_canonical, now_unix, verify_signature};

const INVITE_VERSION: u8 = 2;
const INVITE_VERSION_LEGACY: u8 = 1;
const INVITE_SIGNING_DOMAIN_V1: &[u8] = b"ovvc/invite/v1\0";
const INVITE_SIGNING_DOMAIN_V2: &[u8] = b"ovvc/invite/v2\0";
const MAX_INVITE_LEN: usize = 8192;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InviteBody {
    pub version: u8,
    pub guild_id: GuildId,
    pub guild_name: String,
    pub host: AuthorId,
    pub addresses: Vec<String>,
    pub created_at: u64,
    pub expires_at: Option<u64>,
    /// The founder the invite pins for the guild.
    ///
    /// A joining node stores this as the only founder it will accept in a
    /// fresh `GuildCreated`, so an attacker who learns the guild id cannot
    /// claim the guild before the real history arrives. Version 2 always
    /// carries it; a version 1 invite decodes with the host as the pin,
    /// because version 1 had no separate founder field.
    pub founder: AuthorId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Invite {
    pub body: InviteBody,
    pub signature: Vec<u8>,
}

/// The pre-founder invite shape, kept only to decode codes minted before
/// `founder` existed.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct InviteV1 {
    body: InviteBodyV1,
    signature: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct InviteBodyV1 {
    version: u8,
    guild_id: GuildId,
    guild_name: String,
    host: AuthorId,
    addresses: Vec<String>,
    created_at: u64,
    expires_at: Option<u64>,
}

impl Invite {
    /// Mint an invite hosted by its founder.
    ///
    /// Delegated admin invites are not modelled yet, so the host is the
    /// founder. Use [`Invite::new_with_founder`] when the founder is known
    /// separately (for example from a synced guild record); it rejects a host
    /// that is not that founder.
    pub fn new(
        guild_id: GuildId,
        guild_name: String,
        host: &Identity,
        addresses: Vec<String>,
        expires_at: Option<u64>,
    ) -> Result<Self> {
        Self::new_with_founder(
            guild_id,
            guild_name,
            host,
            host.author_id(),
            addresses,
            expires_at,
        )
    }

    /// Mint an invite that pins `founder` and is hosted by `host`.
    ///
    /// The host must be the founder until the roster carries delegated
    /// admins. Binding here, at mint, stops any member (or stranger) from
    /// minting a code that looks authoritative for a guild it does not own.
    pub fn new_with_founder(
        guild_id: GuildId,
        guild_name: String,
        host: &Identity,
        founder: AuthorId,
        addresses: Vec<String>,
        expires_at: Option<u64>,
    ) -> Result<Self> {
        if host.author_id() != founder {
            return Err(CoreError::InvalidInput(
                "invite host is not the commune founder".to_string(),
            ));
        }
        let body = InviteBody {
            version: INVITE_VERSION,
            guild_id,
            guild_name,
            host: host.author_id(),
            addresses,
            created_at: now_unix(),
            expires_at,
            founder,
        };
        let signature = host.sign_bytes(&signing_bytes(&body)?);
        let invite = Self { body, signature };
        // Refuse to mint a code our own decoder would reject. The text is what
        // travels out of band, so the limit applies to the encoded form.
        invite.encode()?;
        Ok(invite)
    }

    pub fn verify(&self) -> Result<()> {
        match self.body.version {
            INVITE_VERSION | INVITE_VERSION_LEGACY => {}
            other => {
                return Err(CoreError::InvalidInput(format!(
                    "unsupported invite version: {other}"
                )));
            }
        }
        if self.body.host != self.body.founder {
            // Delegated admin invites land with the roster roles; until then
            // only the founder may host a code. This applies to the legacy
            // version too: a v1 signature covers only the host, so accepting a
            // body whose founder differs would let it carry an unsigned pin.
            return Err(CoreError::InvalidInput(
                "invite host is not the commune founder".to_string(),
            ));
        }
        verify_signature(
            &self.body.host.0,
            &signing_bytes(&self.body)?,
            &self.signature,
        )?;
        if let Some(expires_at) = self.body.expires_at
            && now_unix() >= expires_at
        {
            return Err(CoreError::InvalidInput("invite has expired".to_string()));
        }
        Ok(())
    }

    pub fn encode(&self) -> Result<String> {
        let bytes = postcard::to_allocvec(self)?;
        let encoded = URL_SAFE_NO_PAD.encode(bytes);
        if encoded.len() > MAX_INVITE_LEN {
            return Err(CoreError::InvalidInput(format!(
                "invite is too large: {} characters",
                encoded.len()
            )));
        }
        Ok(encoded)
    }

    pub fn decode(value: &str) -> Result<Self> {
        let value = value.trim();
        if value.len() > MAX_INVITE_LEN {
            return Err(CoreError::InvalidInput("invite is too large".to_string()));
        }
        let bytes = URL_SAFE_NO_PAD.decode(value).map_err(|error| {
            CoreError::InvalidInput(format!("invalid invite encoding: {error}"))
        })?;
        // Try the current shape first. A version 1 code has no founder field,
        // so it fails to decode here and falls through to the legacy reader.
        if let Ok(mut invite) = decode_canonical::<Self>(&bytes) {
            // A body tagged version 1 can still decode as the current shape if
            // it also carries a founder field. That field is outside the v1
            // signature, so force the pin back to the signed host.
            if invite.body.version == INVITE_VERSION_LEGACY {
                invite.body.founder = invite.body.host;
            }
            return Ok(invite);
        }
        let legacy: InviteV1 = decode_canonical(&bytes)?;
        if legacy.body.version != INVITE_VERSION_LEGACY {
            return Err(CoreError::InvalidInput(format!(
                "unsupported invite version: {}",
                legacy.body.version
            )));
        }
        Ok(Self {
            body: InviteBody {
                version: INVITE_VERSION_LEGACY,
                guild_id: legacy.body.guild_id,
                guild_name: legacy.body.guild_name,
                host: legacy.body.host,
                addresses: legacy.body.addresses,
                created_at: legacy.body.created_at,
                expires_at: legacy.body.expires_at,
                // Version 1 had no founder field; the host is the only
                // authority the code names, so it is the safest pin available.
                founder: legacy.body.host,
            },
            signature: legacy.signature,
        })
    }
}

fn signing_bytes(body: &InviteBody) -> Result<Vec<u8>> {
    let (domain, encoded) = if body.version == INVITE_VERSION_LEGACY {
        let legacy = InviteBodyV1 {
            version: body.version,
            guild_id: body.guild_id,
            guild_name: body.guild_name.clone(),
            host: body.host,
            addresses: body.addresses.clone(),
            created_at: body.created_at,
            expires_at: body.expires_at,
        };
        (INVITE_SIGNING_DOMAIN_V1, postcard::to_allocvec(&legacy)?)
    } else {
        (INVITE_SIGNING_DOMAIN_V2, postcard::to_allocvec(body)?)
    };
    let mut bytes = Vec::with_capacity(domain.len() + encoded.len());
    bytes.extend_from_slice(domain);
    bytes.extend_from_slice(&encoded);
    Ok(bytes)
}
