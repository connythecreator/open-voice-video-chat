//! Pure-Rust self-signed DTLS certificate generation.
//!
//! `str0m-rust-crypto` normally asks `dimpl` to generate a certificate through
//! `rcgen`, and `dimpl`'s `rcgen` feature enables `aws-lc-rs`, which builds
//! `aws-lc-sys` with CMake. This module generates the same kind of P-256
//! self-signed certificate with rcgen's no-backend API and RustCrypto's
//! `p256`/`ecdsa`, then hands it to `RtcConfig::set_dtls_cert`.

use std::sync::OnceLock;

use p256::ecdsa::signature::Signer;
use p256::ecdsa::{Signature, SigningKey};
use p256::pkcs8::EncodePrivateKey;
use rand::RngCore;
use rcgen::{
    CertificateParams, DistinguishedName, DnType, IsCa, PublicKeyData, SignatureAlgorithm,
    SigningKey as RcgenSigningKey,
};
use str0m::config::DtlsCert;

use crate::error::{Result, RtcError};

type CertificateBytes = (Vec<u8>, Vec<u8>);
type CertificateResult = std::result::Result<CertificateBytes, String>;

static CERTIFICATE: OnceLock<CertificateResult> = OnceLock::new();

struct P256Key {
    key: SigningKey,
    public: Vec<u8>,
}

impl PublicKeyData for P256Key {
    fn der_bytes(&self) -> &[u8] {
        &self.public
    }

    fn algorithm(&self) -> &'static SignatureAlgorithm {
        &rcgen::PKCS_ECDSA_P256_SHA256
    }
}

impl RcgenSigningKey for P256Key {
    fn sign(&self, msg: &[u8]) -> std::result::Result<Vec<u8>, rcgen::Error> {
        let signature: Signature = self.key.sign(msg);
        Ok(signature.to_der().as_bytes().to_vec())
    }
}

/// Return the process-wide self-signed DTLS certificate.
pub(crate) fn certificate() -> Result<DtlsCert> {
    let (certificate, private_key) = CERTIFICATE
        .get_or_init(generate)
        .as_ref()
        .map_err(|message| RtcError::WebRtc(message.clone()))?;
    Ok(DtlsCert {
        certificate: certificate.clone(),
        private_key: private_key.clone(),
    })
}

fn generate() -> CertificateResult {
    let key = loop {
        let mut secret = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut secret);
        if let Ok(key) = SigningKey::from_slice(&secret) {
            break key;
        }
    };
    let public = key.verifying_key().to_sec1_point(false).as_bytes().to_vec();
    let key = P256Key { key, public };

    let mut params = CertificateParams::new(Vec::<String>::new())
        .map_err(|err| format!("DTLS certificate parameters: {err}"))?;
    let mut distinguished_name = DistinguishedName::new();
    distinguished_name.push(DnType::OrganizationName, "DTLS");
    distinguished_name.push(DnType::CommonName, "DTLS Peer");
    params.distinguished_name = distinguished_name;
    params.is_ca = IsCa::NoCa;

    let not_before = time::OffsetDateTime::now_utc();
    params.not_before = not_before;
    params.not_after = not_before + time::Duration::days(365);

    let mut serial = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut serial);
    params.serial_number = Some(serial.to_vec().into());

    let certificate = params
        .self_signed(&key)
        .map_err(|err| format!("DTLS certificate signing: {err}"))?;
    let private_key = key
        .key
        .to_pkcs8_der()
        .map_err(|err| format!("DTLS private key encoding: {err}"))?
        .as_bytes()
        .to_vec();

    Ok((certificate.der().to_vec(), private_key))
}
