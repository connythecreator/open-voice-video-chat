use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rand::RngCore;
use rand::rngs::OsRng;
use serde::{Deserialize, Serialize};

use crate::error::{CoreError, Result};
use crate::identity::Identity;
use crate::model::{AuthorId, GuildId, decode_canonical, now_unix, verify_signature};

/// The release-aligned invite version this binary mints.
///
/// The invite version used to be a `u8` counter: 1 was the pre-founder body,
/// 2 added `founder`, and 3 added the admission fields. At v1.0.0 the public
/// version is set by the release, so the wire now carries this string and a
/// code minted here says `"1.0.0"`.
///
/// Codes minted before the change keep their `u8` version internally and are
/// still decoded and verified under their old signing domains. Use
/// [`Invite::is_release_aligned`] when a decision depends on which shape a
/// decoded code has; do not compare the string around the codebase.
pub const INVITE_VERSION: &str = "1.0.0";

/// The shipped version that added the admission fields (`invite_id`,
/// `single_use`, `invitee`).
const INVITE_VERSION_V3: u8 = 3;
/// The shipped version that added `founder`.
const INVITE_VERSION_V2: u8 = 2;
/// The pre-founder version, kept only to decode codes minted before `founder`.
const INVITE_VERSION_V1: u8 = 1;

const INVITE_SIGNING_DOMAIN_V1: &[u8] = b"ovvc/invite/v1\0";
const INVITE_SIGNING_DOMAIN_V2: &[u8] = b"ovvc/invite/v2\0";
const INVITE_SIGNING_DOMAIN_V3: &[u8] = b"ovvc/invite/v3\0";
/// Signing domain for release-aligned (string-version) codes.
///
/// It never collides with a legacy `vN` domain, so a signature made over a u8
/// body cannot authorise an otherwise identical string-version body. The
/// version string itself is part of the signed body.
const INVITE_SIGNING_DOMAIN_RELEASE: &[u8] = b"ovvc/invite/release\0";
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
    /// The release-aligned version string ([`INVITE_VERSION`]) for a code this
    /// binary mints.
    ///
    /// A legacy code decoded from the wire keeps its u8 version internally and
    /// exposes it here as the decimal text (`"1"`, `"2"` or `"3"`), so the
    /// field always has a human-readable value. [`Invite::is_release_aligned`]
    /// is the authority on which shape a decoded code has.
    pub version: String,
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
    /// The u8 version of a legacy code, or `None` for a release-aligned code.
    ///
    /// Not part of the wire shape: a release-aligned body serializes only
    /// `version`, and a legacy body is written through its own `u8` struct in
    /// [`Invite::encode`].
    #[serde(skip)]
    legacy_version: Option<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Invite {
    pub body: InviteBody,
    pub signature: Vec<u8>,
}

/// The version 3 body, kept only to decode and re-encode codes that shipped.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct InviteBodyV3 {
    version: u8,
    guild_id: GuildId,
    guild_name: String,
    host: AuthorId,
    addresses: Vec<String>,
    created_at: u64,
    expires_at: Option<u64>,
    founder: AuthorId,
    invite_id: InviteId,
    single_use: bool,
    invitee: Option<AuthorId>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct InviteV3 {
    body: InviteBodyV3,
    signature: Vec<u8>,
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
        debug_assert_eq!(body.legacy_version, Some(INVITE_VERSION_V1));
        Self {
            version: body.legacy_version.unwrap_or(INVITE_VERSION_V1),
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
        debug_assert_eq!(body.legacy_version, Some(INVITE_VERSION_V2));
        Self {
            version: body.legacy_version.unwrap_or(INVITE_VERSION_V2),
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

impl From<&InviteBody> for InviteBodyV3 {
    fn from(body: &InviteBody) -> Self {
        debug_assert_eq!(body.legacy_version, Some(INVITE_VERSION_V3));
        Self {
            version: body.legacy_version.unwrap_or(INVITE_VERSION_V3),
            guild_id: body.guild_id,
            guild_name: body.guild_name.clone(),
            host: body.host,
            addresses: body.addresses.clone(),
            created_at: body.created_at,
            expires_at: body.expires_at,
            founder: body.founder,
            invite_id: body.invite_id,
            single_use: body.single_use,
            invitee: body.invitee,
        }
    }
}

impl Invite {
    /// Mint a release-aligned invite hosted by its founder.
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

    /// Mint a release-aligned invite that pins `founder` and is hosted by
    /// `host`.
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

    /// Mint a release-aligned invite with explicit admission options.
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
            version: INVITE_VERSION.to_string(),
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
            legacy_version: None,
        };
        let signature = host.sign_bytes(&signing_bytes(&body)?);
        let invite = Self { body, signature };
        // Refuse to mint a code our own decoder would reject. The text is what
        // travels out of band, so the limit applies to the encoded form.
        invite.encode()?;
        Ok(invite)
    }

    /// Whether this code uses the release-aligned string version rather than
    /// one of the legacy u8 versions.
    pub fn is_release_aligned(&self) -> bool {
        self.body.legacy_version.is_none()
    }

    /// The legacy u8 version of a pre-release-aligned code, if it is one.
    pub fn legacy_version(&self) -> Option<u8> {
        self.body.legacy_version
    }

    /// Whether the code carries the admission fields (`invite_id`,
    /// `single_use`, `invitee`): every release-aligned code and legacy v3.
    pub fn is_admission_capable(&self) -> bool {
        match self.body.legacy_version {
            None => self.body.version == INVITE_VERSION,
            Some(version) => version == INVITE_VERSION_V3,
        }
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
        match self.body.legacy_version {
            None => {
                if self.body.version != INVITE_VERSION {
                    return Err(unsupported_string_version(&self.body.version));
                }
            }
            Some(version) => {
                if !matches!(
                    version,
                    INVITE_VERSION_V1 | INVITE_VERSION_V2 | INVITE_VERSION_V3
                ) {
                    return Err(unsupported_legacy_version(version));
                }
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
        // Encode the shape the body's version names. A decoded legacy code
        // must re-encode byte-for-byte under its own u8 shape; a
        // release-aligned code writes the string version.
        let bytes = match self.body.legacy_version {
            Some(INVITE_VERSION_V1) => postcard::to_allocvec(&InviteV1 {
                body: InviteBodyV1::from(&self.body),
                signature: self.signature.clone(),
            })?,
            Some(INVITE_VERSION_V2) => postcard::to_allocvec(&InviteV2 {
                body: InviteBodyV2::from(&self.body),
                signature: self.signature.clone(),
            })?,
            Some(INVITE_VERSION_V3) => postcard::to_allocvec(&InviteV3 {
                body: InviteBodyV3::from(&self.body),
                signature: self.signature.clone(),
            })?,
            Some(other) => return Err(unsupported_legacy_version(other)),
            None => postcard::to_allocvec(self)?,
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

        // Try the release-aligned shape first. `decode_canonical` re-encodes
        // whatever it parsed and refuses a different byte string, so a legacy
        // body cannot be accepted on a shifted, non-canonical reading.
        let release = decode_canonical::<Self>(&bytes);
        if let Ok(invite) = &release
            && invite.body.version == INVITE_VERSION
        {
            return Ok(invite.clone());
        }

        // A legacy v3 code starts with the u8 version 3, which postcard would
        // read as a one-byte string; the rest of the body then runs three
        // bytes short, so the release reader rejects it. The v3 reader below
        // is what accepts those codes. If postcard ever produced an ambiguous
        // reading, `release` is merely kept as a candidate: the legacy readers
        // run first and the string version is only reported once none of them
        // parsed a known legacy version.
        match decode_canonical::<InviteV3>(&bytes) {
            Ok(v3) if v3.body.version == INVITE_VERSION_V3 => {
                return Ok(Self::from_legacy_v3(v3));
            }
            Ok(v3) if !matches!(v3.body.version, INVITE_VERSION_V1 | INVITE_VERSION_V2) => {
                return Err(unsupported_legacy_version(v3.body.version));
            }
            _ => {}
        }

        // A version 1 code has no founder field at all; a version 2 code has
        // founder but stops there. Both are read by the version 2 reader.
        match decode_canonical::<InviteV2>(&bytes) {
            // A body tagged version 1 can still decode as the version 2
            // shape when it also carries a founder field. That field is
            // outside the version 1 signature, so force the pin back to
            // the signed host.
            Ok(v2) if v2.body.version == INVITE_VERSION_V1 => {
                return Ok(Self::from_legacy_v1_via_v2(v2));
            }
            Ok(v2) if v2.body.version == INVITE_VERSION_V2 => {
                return Ok(Self::from_legacy_v2(v2));
            }
            Ok(v2) if v2.body.version != INVITE_VERSION_V3 => {
                return Err(unsupported_legacy_version(v2.body.version));
            }
            _ => {}
        }

        match decode_canonical::<InviteV1>(&bytes) {
            Ok(legacy) if legacy.body.version == INVITE_VERSION_V1 => {
                Ok(Self::from_legacy_v1(legacy))
            }
            Ok(legacy) => Err(unsupported_legacy_version(legacy.body.version)),
            Err(error) => match release {
                // No legacy shape matched but the release shape parsed: the
                // version string is well-formed enough to decode and simply
                // names a release this binary does not support.
                Ok(invite) => Err(unsupported_string_version(&invite.body.version)),
                // Nothing parsed: report the structural error.
                Err(_) => Err(error),
            },
        }
    }

    fn from_legacy_v3(v3: InviteV3) -> Self {
        Self {
            body: InviteBody {
                version: INVITE_VERSION_V3.to_string(),
                guild_id: v3.body.guild_id,
                guild_name: v3.body.guild_name,
                host: v3.body.host,
                addresses: v3.body.addresses,
                created_at: v3.body.created_at,
                expires_at: v3.body.expires_at,
                founder: v3.body.founder,
                invite_id: v3.body.invite_id,
                single_use: v3.body.single_use,
                invitee: v3.body.invitee,
                legacy_version: Some(INVITE_VERSION_V3),
            },
            signature: v3.signature,
        }
    }

    fn from_legacy_v2(v2: InviteV2) -> Self {
        Self {
            body: InviteBody {
                version: INVITE_VERSION_V2.to_string(),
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
                legacy_version: Some(INVITE_VERSION_V2),
            },
            signature: v2.signature,
        }
    }

    fn from_legacy_v1_via_v2(v2: InviteV2) -> Self {
        Self {
            body: InviteBody {
                version: INVITE_VERSION_V1.to_string(),
                guild_id: v2.body.guild_id,
                guild_name: v2.body.guild_name,
                host: v2.body.host,
                addresses: v2.body.addresses,
                created_at: v2.body.created_at,
                expires_at: v2.body.expires_at,
                founder: v2.body.host,
                invite_id: [0u8; INVITE_ID_BYTES],
                single_use: false,
                invitee: None,
                legacy_version: Some(INVITE_VERSION_V1),
            },
            signature: v2.signature,
        }
    }

    fn from_legacy_v1(legacy: InviteV1) -> Self {
        Self {
            body: InviteBody {
                version: INVITE_VERSION_V1.to_string(),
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
                legacy_version: Some(INVITE_VERSION_V1),
            },
            signature: legacy.signature,
        }
    }
}

fn unsupported_string_version(version: &str) -> CoreError {
    CoreError::InvalidInput(format!("unsupported invite version: {version}"))
}

fn unsupported_legacy_version(version: u8) -> CoreError {
    CoreError::InvalidInput(format!("unsupported invite version: {version}"))
}

fn signing_bytes(body: &InviteBody) -> Result<Vec<u8>> {
    let (domain, encoded) = match body.legacy_version {
        Some(INVITE_VERSION_V1) => (
            INVITE_SIGNING_DOMAIN_V1,
            postcard::to_allocvec(&InviteBodyV1::from(body))?,
        ),
        Some(INVITE_VERSION_V2) => (
            INVITE_SIGNING_DOMAIN_V2,
            postcard::to_allocvec(&InviteBodyV2::from(body))?,
        ),
        Some(INVITE_VERSION_V3) => (
            INVITE_SIGNING_DOMAIN_V3,
            postcard::to_allocvec(&InviteBodyV3::from(body))?,
        ),
        Some(other) => return Err(unsupported_legacy_version(other)),
        None => (INVITE_SIGNING_DOMAIN_RELEASE, postcard::to_allocvec(body)?),
    };
    let mut bytes = Vec::with_capacity(domain.len() + encoded.len());
    bytes.extend_from_slice(domain);
    bytes.extend_from_slice(&encoded);
    Ok(bytes)
}
