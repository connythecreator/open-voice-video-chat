use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rand::RngCore;
use rand::rngs::OsRng;
use serde::{Deserialize, Serialize};

use crate::error::{CoreError, Result};
use crate::identity::Identity;
use crate::model::{AuthorId, GuildId, decode_canonical, now_unix, verify_signature};

/// The invite body version this binary mints.
///
/// The membership design calls the admission invite `InviteBodyV2`, but version
/// 2 already shipped carrying `founder` and is signed into codes in the wild,
/// so it must not be reshaped. Admission therefore adds version 3: every
/// version 2 field, plus `invite_id`, `single_use` and the optional `invitee`.
/// Versions 1 and 2 still decode and verify exactly as before.
pub const INVITE_VERSION: u8 = 3;
/// The shipped version that added `founder`.
const INVITE_VERSION_FOUNDER: u8 = 2;
/// The pre-founder version, kept only to decode codes minted before `founder`.
const INVITE_VERSION_LEGACY: u8 = 1;
const INVITE_SIGNING_DOMAIN_V1: &[u8] = b"ovvc/invite/v1\0";
const INVITE_SIGNING_DOMAIN_V2: &[u8] = b"ovvc/invite/v2\0";
const INVITE_SIGNING_DOMAIN_V3: &[u8] = b"ovvc/invite/v3\0";
const MAX_INVITE_LEN: usize = 8192;

/// Width of an invite id.
///
/// 128 random bits, per the membership design: it is an opaque handle for the
/// single-use and replay bookkeeping, never a bearer secret of its own, so 16
/// bytes are plenty and keep the code short.
pub const INVITE_ID_BYTES: usize = 16;
/// The opaque id of one minted invite.
pub type InviteId = [u8; INVITE_ID_BYTES];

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
    /// Version 3: the random id a `MemberJoinedV2` proof names.
    ///
    /// Versions 1 and 2 decode with the all-zero id, because they have no
    /// invite id. A proof for a pre-version-3 body is rejected on sight.
    pub invite_id: InviteId,
    /// Version 3: whether the code may admit only one author.
    ///
    /// The store enforces it: a second author redeeming the same invite id is
    /// refused with `invite already used`. A multi-use code stays redeemable.
    pub single_use: bool,
    /// Version 3: the author this code was minted for, when the host knows it.
    ///
    /// `None` keeps the code a bearer token that any key may redeem.
    pub invitee: Option<AuthorId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Invite {
    pub body: InviteBody,
    pub signature: Vec<u8>,
}

/// The version 2 body, kept only to decode codes that already shipped.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct InviteBodyV2 {
    version: u8,
    guild_id: GuildId,
    guild_name: String,
    host: AuthorId,
    addresses: Vec<String>,
    created_at: u64,
    expires_at: Option<u64>,
    founder: AuthorId,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct InviteV2 {
    body: InviteBodyV2,
    signature: Vec<u8>,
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

impl From<&InviteBody> for InviteBodyV1 {
    fn from(body: &InviteBody) -> Self {
        Self {
            version: body.version,
            guild_id: body.guild_id,
            guild_name: body.guild_name.clone(),
            host: body.host,
            addresses: body.addresses.clone(),
            created_at: body.created_at,
            expires_at: body.expires_at,
        }
    }
}

impl From<&InviteBody> for InviteBodyV2 {
    fn from(body: &InviteBody) -> Self {
        Self {
            version: body.version,
            guild_id: body.guild_id,
            guild_name: body.guild_name.clone(),
            host: body.host,
            addresses: body.addresses.clone(),
            created_at: body.created_at,
            expires_at: body.expires_at,
            founder: body.founder,
        }
    }
}

impl Invite {
    /// Mint a version 3 invite hosted by its founder.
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

    /// Mint a version 3 invite that pins `founder` and is hosted by `host`.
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
        Self::new_with_admission(
            guild_id, guild_name, host, founder, addresses, expires_at, false, None,
        )
    }

    /// Mint a version 3 invite with explicit admission options.
    ///
    /// This is the entry point the invite CLI uses once `--single-use` and
    /// `--for <author>` exist. The options are part of the signed body, so they
    /// have to be chosen before signing and cannot be edited afterwards.
    #[allow(clippy::too_many_arguments)]
    pub fn new_with_admission(
        guild_id: GuildId,
        guild_name: String,
        host: &Identity,
        founder: AuthorId,
        addresses: Vec<String>,
        expires_at: Option<u64>,
        single_use: bool,
        invitee: Option<AuthorId>,
    ) -> Result<Self> {
        if host.author_id() != founder {
            return Err(CoreError::InvalidInput(
                "invite host is not the commune founder".to_string(),
            ));
        }
        let mut invite_id = [0u8; INVITE_ID_BYTES];
        OsRng.fill_bytes(&mut invite_id);
        let body = InviteBody {
            version: INVITE_VERSION,
            guild_id,
            guild_name,
            host: host.author_id(),
            addresses,
            created_at: now_unix(),
            expires_at,
            founder,
            invite_id,
            single_use,
            invitee,
        };
        let signature = host.sign_bytes(&signing_bytes(&body)?);
        let invite = Self { body, signature };
        // Refuse to mint a code our own decoder would reject. The text is what
        // travels out of band, so the limit applies to the encoded form.
        invite.encode()?;
        Ok(invite)
    }

    /// Verify the code: version, founder binding, signature and expiry.
    pub fn verify(&self) -> Result<()> {
        self.verify_signed()?;
        if let Some(expires_at) = self.body.expires_at
            && now_unix() >= expires_at
        {
            return Err(CoreError::InvalidInput("invite has expired".to_string()));
        }
        Ok(())
    }

    /// Verify the signed part of the code, without applying expiry against the
    /// local clock.
    ///
    /// Admission proofs are checked against the timestamp of the event that
    /// carries them, not against "now", so a log re-opened years later still
    /// verifies. Those callers use this method and apply expiry themselves.
    pub fn verify_signed(&self) -> Result<()> {
        match self.body.version {
            INVITE_VERSION | INVITE_VERSION_FOUNDER | INVITE_VERSION_LEGACY => {}
            other => {
                return Err(CoreError::InvalidInput(format!(
                    "unsupported invite version: {other}"
                )));
            }
        }
        if self.body.host != self.body.founder {
            // Delegated admin invites land with the roster roles; until then
            // only the founder may host a code. This applies to every version,
            // legacy included: a version 1 signature covers only the host, so
            // accepting a body whose founder differs would let it carry an
            // unsigned pin.
            return Err(CoreError::InvalidInput(
                "invite host is not the commune founder".to_string(),
            ));
        }
        verify_signature(
            &self.body.host.0,
            &signing_bytes(&self.body)?,
            &self.signature,
        )?;
        Ok(())
    }

    pub fn encode(&self) -> Result<String> {
        // Encode the shape the body's version names. A decoded version 1 or 2
        // code must re-encode byte-for-byte, and a version 3 code must not grow
        // the version 2 fields.
        let bytes = match self.body.version {
            INVITE_VERSION_LEGACY => postcard::to_allocvec(&InviteV1 {
                body: InviteBodyV1::from(&self.body),
                signature: self.signature.clone(),
            })?,
            INVITE_VERSION_FOUNDER => postcard::to_allocvec(&InviteV2 {
                body: InviteBodyV2::from(&self.body),
                signature: self.signature.clone(),
            })?,
            _ => postcard::to_allocvec(self)?,
        };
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
        // Try the current shape first. A version 1 or 2 code lacks the version
        // 3 fields, so it fails to decode here and falls through to its own
        // reader.
        if let Ok(invite) = decode_canonical::<Self>(&bytes) {
            if invite.body.version != INVITE_VERSION {
                return Err(CoreError::InvalidInput(format!(
                    "unsupported invite version: {}",
                    invite.body.version
                )));
            }
            return Ok(invite);
        }
        // A version 1 code has no founder field at all; a version 2 code has
        // founder but stops there. Both are read by the version 2 reader.
        if let Ok(v2) = decode_canonical::<InviteV2>(&bytes) {
            if v2.body.version == INVITE_VERSION_LEGACY {
                // A body tagged version 1 can still decode as the version 2
                // shape when it also carries a founder field. That field is
                // outside the version 1 signature, so force the pin back to
                // the signed host.
                let founder = v2.body.host;
                return Ok(Self {
                    body: InviteBody {
                        version: INVITE_VERSION_LEGACY,
                        guild_id: v2.body.guild_id,
                        guild_name: v2.body.guild_name,
                        host: v2.body.host,
                        addresses: v2.body.addresses,
                        created_at: v2.body.created_at,
                        expires_at: v2.body.expires_at,
                        founder,
                        invite_id: [0u8; INVITE_ID_BYTES],
                        single_use: false,
                        invitee: None,
                    },
                    signature: v2.signature,
                });
            }
            if v2.body.version == INVITE_VERSION_FOUNDER {
                return Ok(Self {
                    body: InviteBody {
                        version: INVITE_VERSION_FOUNDER,
                        guild_id: v2.body.guild_id,
                        guild_name: v2.body.guild_name,
                        host: v2.body.host,
                        addresses: v2.body.addresses,
                        created_at: v2.body.created_at,
                        expires_at: v2.body.expires_at,
                        founder: v2.body.founder,
                        invite_id: [0u8; INVITE_ID_BYTES],
                        single_use: false,
                        invitee: None,
                    },
                    signature: v2.signature,
                });
            }
            return Err(CoreError::InvalidInput(format!(
                "unsupported invite version: {}",
                v2.body.version
            )));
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
                invite_id: [0u8; INVITE_ID_BYTES],
                single_use: false,
                invitee: None,
            },
            signature: legacy.signature,
        })
    }
}

fn signing_bytes(body: &InviteBody) -> Result<Vec<u8>> {
    let (domain, encoded) = match body.version {
        INVITE_VERSION_LEGACY => (
            INVITE_SIGNING_DOMAIN_V1,
            postcard::to_allocvec(&InviteBodyV1::from(body))?,
        ),
        INVITE_VERSION_FOUNDER => (
            INVITE_SIGNING_DOMAIN_V2,
            postcard::to_allocvec(&InviteBodyV2::from(body))?,
        ),
        _ => (INVITE_SIGNING_DOMAIN_V3, postcard::to_allocvec(body)?),
    };
    let mut bytes = Vec::with_capacity(domain.len() + encoded.len());
    bytes.extend_from_slice(domain);
    bytes.extend_from_slice(&encoded);
    Ok(bytes)
}
