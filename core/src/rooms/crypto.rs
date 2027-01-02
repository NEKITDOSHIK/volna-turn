// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
//! Cryptographic primitives for the VK TURN messenger.
//!
//! * Password-based keys are derived with PBKDF2-HMAC-SHA256 (never a bare
//!   SHA-256 of the password).
//! * Signaling payloads (VK `custom-data`) are sealed with AES-256-GCM.
//! * Room keys are wrapped to a joiner's X25519 public key using an ephemeral
//!   ECDH exchange, so only that joiner can unwrap the room key even though
//!   the signaling broadcast is visible to every call participant.
//! * Per-link traffic keys are derived from the room key with HMAC-SHA256.

use aes_gcm::{
    Aes256Gcm, Nonce,
    aead::{Aead, KeyInit, Payload},
};
use anyhow::{Context, Result, anyhow, bail};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use hmac::digest::KeyInit as HmacKeyInit;
use hmac::{Hmac, Mac};
use rand::Rng;
use sha2::{Digest, Sha256};
use x25519_dalek::{PublicKey, StaticSecret};

pub type HmacSha256 = Hmac<Sha256>;

/// PBKDF2-HMAC-SHA256 iteration count used for password-derived keys.
pub const PASSWORD_ITERATIONS: u32 = 120_000;

pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut out = [0u8; N];
    rand::rng().fill_bytes(&mut out);
    out
}

pub fn random_hex(bytes: usize) -> String {
    let mut out = vec![0u8; bytes];
    rand::rng().fill_bytes(&mut out);
    hex::encode(out)
}

pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher.finalize().into()
}

pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut mac = <HmacSha256 as HmacKeyInit>::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(data);
    mac.finalize().into_bytes().into()
}

/// PBKDF2-HMAC-SHA256 (RFC 8018). `iterations` is clamped to at least 1.
pub fn pbkdf2_sha256(password: &[u8], salt: &[u8], iterations: u32, out: &mut [u8]) {
    let iterations = iterations.max(1);
    let mut block_index: u32 = 1;
    let mut produced = 0usize;
    while produced < out.len() {
        let mut salted = Vec::with_capacity(salt.len() + 4);
        salted.extend_from_slice(salt);
        salted.extend_from_slice(&block_index.to_be_bytes());
        let mut u = hmac_sha256(password, &salted);
        let mut t = u;
        for _ in 1..iterations {
            u = hmac_sha256(password, &u);
            for (a, b) in t.iter_mut().zip(u.iter()) {
                *a ^= *b;
            }
        }
        let take = (out.len() - produced).min(32);
        out[produced..produced + take].copy_from_slice(&t[..take]);
        produced += take;
        block_index = block_index.wrapping_add(1);
    }
}

/// Key used to encrypt signaling envelopes shared by everyone in the room
/// (password holders). Input key material is the password.
pub fn derive_password_key(password: &str, room_id: &str, iterations: u32) -> [u8; 32] {
    let mut key = [0u8; 32];
    let salt = format!("volna:signal:v1:{room_id}");
    pbkdf2_sha256(password.as_bytes(), salt.as_bytes(), iterations, &mut key);
    key
}

/// Key used to encrypt the local history file at rest.
pub fn derive_store_key(password: &str, room_id: &str, iterations: u32) -> [u8; 32] {
    let mut key = [0u8; 32];
    let salt = format!("volna:store:v1:{room_id}");
    pbkdf2_sha256(password.as_bytes(), salt.as_bytes(), iterations, &mut key);
    key
}

/// AES-256-GCM encrypt with a random 96-bit nonce. Output: nonce || ciphertext+tag.
pub fn seal_aes(key: &[u8; 32], aad: &[u8], plaintext: &[u8]) -> Result<Vec<u8>> {
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| anyhow!("invalid AES-256 key"))?;
    let nonce_bytes: [u8; 12] = random_bytes();
    let ciphertext = cipher
        .encrypt(
            &Nonce::from(nonce_bytes),
            Payload {
                msg: plaintext,
                aad,
            },
        )
        .map_err(|_| anyhow!("AES-GCM encryption failed"))?;
    let mut out = Vec::with_capacity(12 + ciphertext.len());
    out.extend_from_slice(&nonce_bytes);
    out.extend_from_slice(&ciphertext);
    Ok(out)
}

/// AES-256-GCM decrypt data produced by [`seal_aes`].
pub fn open_aes(key: &[u8; 32], aad: &[u8], data: &[u8]) -> Result<Vec<u8>> {
    if data.len() < 12 + 16 {
        bail!("ciphertext is too short");
    }
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| anyhow!("invalid AES-256 key"))?;
    let (nonce, ciphertext) = data.split_at(12);
    let nonce: [u8; 12] = nonce.try_into().map_err(|_| anyhow!("ciphertext is too short"))?;
    cipher
        .decrypt(
            &Nonce::from(nonce),
            Payload {
                msg: ciphertext,
                aad,
            },
        )
        .map_err(|_| anyhow!("decryption failed: wrong password/key or corrupted data"))
}

fn signal_aad(room_id: &str) -> String {
    format!("volna:signal-aad:v1:{room_id}")
}

/// Encrypt a signaling payload (sent inside VK `custom-data`) to base64.
pub fn seal_signal(password_key: &[u8; 32], room_id: &str, plaintext: &[u8]) -> Result<String> {
    let sealed = seal_aes(password_key, signal_aad(room_id).as_bytes(), plaintext)?;
    Ok(BASE64.encode(sealed))
}

/// Decrypt a signaling payload received via VK `custom-data`.
pub fn open_signal(password_key: &[u8; 32], room_id: &str, blob_b64: &str) -> Result<Vec<u8>> {
    let raw = BASE64
        .decode(blob_b64.trim())
        .context("signaling payload is not valid base64")?;
    open_aes(password_key, signal_aad(room_id).as_bytes(), &raw)
}

/// X25519 identity used to receive a wrapped room key.
pub struct KeyPair {
    secret: StaticSecret,
    public: [u8; 32],
}

impl KeyPair {
    pub fn generate() -> Self {
        let secret = StaticSecret::from(random_bytes::<32>());
        let public = PublicKey::from(&secret).to_bytes();
        Self { secret, public }
    }

    pub fn public_key(&self) -> [u8; 32] {
        self.public
    }

    fn shared_secret(&self, remote_public: &[u8; 32]) -> [u8; 32] {
        let shared = self
            .secret
            .diffie_hellman(&PublicKey::from(*remote_public));
        shared.as_bytes().to_vec().try_into().expect("32-byte shared secret")
    }

    /// Unwrap a value produced by [`wrap_for`] addressed to this key pair.
    pub fn unwrap_from(
        &self,
        ephemeral_public: &[u8; 32],
        aad: &[u8],
        wrapped: &[u8],
    ) -> Result<Vec<u8>> {
        let shared = self.shared_secret(ephemeral_public);
        let mut material = Vec::with_capacity(64);
        material.extend_from_slice(&shared);
        material.extend_from_slice(b"volna:wrap:v1");
        let wrap_key = sha256(&material);
        open_aes(&wrap_key, aad, wrapped)
    }
}

/// Wrap `plaintext` so only the holder of `recipient_public`'s private key can
/// unwrap it. Returns the ephemeral public key and the sealed blob.
pub fn wrap_for(
    recipient_public: &[u8; 32],
    aad: &[u8],
    plaintext: &[u8],
) -> Result<([u8; 32], Vec<u8>)> {
    let ephemeral = KeyPair::generate();
    let shared = ephemeral.shared_secret(recipient_public);
    let mut material = Vec::with_capacity(64);
    material.extend_from_slice(&shared);
    material.extend_from_slice(b"volna:wrap:v1");
    let wrap_key = sha256(&material);
    let wrapped = seal_aes(&wrap_key, aad, plaintext)?;
    Ok((ephemeral.public, wrapped))
}

pub fn encode_b64(data: &[u8]) -> String {
    BASE64.encode(data)
}

pub fn decode_b64(value: &str) -> Result<Vec<u8>> {
    BASE64.decode(value.trim()).context("invalid base64")
}

pub fn decode_hex_32(value: &str) -> Result<[u8; 32]> {
    let bytes = hex::decode(value.trim()).context("invalid hex")?;
    bytes
        .try_into()
        .map_err(|_| anyhow!("expected 32 bytes of hex data"))
}

pub fn decode_hex_16(value: &str) -> Result<[u8; 16]> {
    let bytes = hex::decode(value.trim()).context("invalid hex")?;
    bytes
        .try_into()
        .map_err(|_| anyhow!("expected 16 bytes of hex data"))
}

/// Per-link symmetric keys. Owner and guest derive opposite directions.
#[derive(Clone)]
pub struct LinkKeys {
    pub send_key: [u8; 32],
    pub recv_key: [u8; 32],
}

pub fn derive_link_keys(room_key: &[u8; 32], guest_id: &str, owner_id: &str) -> LinkKeys {
    let prk = hmac_sha256(
        room_key,
        format!("volna:link:v1|{guest_id}|{owner_id}").as_bytes(),
    );
    let owner_to_guest = hmac_sha256(&prk, b"owner-to-guest");
    let guest_to_owner = hmac_sha256(&prk, b"guest-to-owner");
    LinkKeys {
        send_key: owner_to_guest,
        recv_key: guest_to_owner,
    }
}

pub fn link_keys_for_guest(room_key: &[u8; 32], guest_id: &str, owner_id: &str) -> LinkKeys {
    let mut keys = derive_link_keys(room_key, guest_id, owner_id);
    std::mem::swap(&mut keys.send_key, &mut keys.recv_key);
    keys
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pbkdf2_matches_rfc_vector() {
        // RFC 7914 / common PBKDF2-HMAC-SHA256 vector: c=1
        let mut out = [0u8; 32];
        pbkdf2_sha256(b"password", b"salt", 1, &mut out);
        assert_eq!(
            hex::encode(out),
            "120fb6cffcf8b32c43e7225256c4f837a86548c92ccc35480805987cb70be17b"
        );
        let mut out2 = [0u8; 32];
        pbkdf2_sha256(b"password", b"salt", 2, &mut out2);
        assert_eq!(
            hex::encode(out2),
            "ae4d0c95af6b46d32d0adff928f06dd02a303f8ef3c251dfd6e2d85a95474c43"
        );
    }

    #[test]
    fn signal_round_trip_and_wrong_password_rejected() {
        let room = "room-1";
        let key = derive_password_key("secret", room, 10);
        let blob = seal_signal(&key, room, b"hello").unwrap();
        assert_eq!(open_signal(&key, room, &blob).unwrap(), b"hello");

        let wrong = derive_password_key("other", room, 10);
        assert!(open_signal(&wrong, room, &blob).is_err());
        // A payload for another room must not open either (AAD binds room id).
        assert!(open_signal(&key, "room-2", &blob).is_err());
    }

    #[test]
    fn wrapped_room_key_only_opens_for_recipient() {
        let recipient = KeyPair::generate();
        let stranger = KeyPair::generate();
        let (ephemeral, wrapped) =
            wrap_for(&recipient.public_key(), b"approval-aad", b"room-key-material").unwrap();
        assert_eq!(
            recipient
                .unwrap_from(&ephemeral, b"approval-aad", &wrapped)
                .unwrap(),
            b"room-key-material"
        );
        assert!(stranger.unwrap_from(&ephemeral, b"approval-aad", &wrapped).is_err());
        assert!(recipient.unwrap_from(&ephemeral, b"other-aad", &wrapped).is_err());
    }

    #[test]
    fn link_keys_are_directionally_opposite() {
        let room_key = [9u8; 32];
        let owner = derive_link_keys(&room_key, "guest", "owner");
        let guest = link_keys_for_guest(&room_key, "guest", "owner");
        assert_eq!(owner.send_key, guest.recv_key);
        assert_eq!(owner.recv_key, guest.send_key);
        assert_ne!(owner.send_key, owner.recv_key);
    }
}
