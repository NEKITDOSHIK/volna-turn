use anyhow::{bail, Result};
use aes_gcm::{aead::{Aead, KeyInit}, Aes256Gcm, Nonce};
use rand::Rng;

pub const MAGIC: &[u8; 4] = b"MGS1";
pub const MAX_FRAME: usize = 64 * 1024;

pub fn seal(room: &str, sender: &str, sequence: u64, text: &[u8], key: &[u8; 32]) -> Result<Vec<u8>> {
    if text.len() > MAX_FRAME { bail!("message too large"); }
    let mut nonce = [0u8; 12];
    rand::rng().fill_bytes(&mut nonce);
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| anyhow::anyhow!("invalid key"))?;
    let mut aad = Vec::new();
    put_string(&mut aad, room)?;
    put_string(&mut aad, sender)?;
    aad.extend_from_slice(&sequence.to_be_bytes());
    let encrypted = cipher.encrypt(&Nonce::from(nonce), aes_gcm::aead::Payload { msg: text, aad: &aad })?;
    let mut frame = Vec::with_capacity(32 + aad.len() + encrypted.len());
    frame.extend_from_slice(MAGIC);
    frame.extend_from_slice(&sequence.to_be_bytes());
    frame.extend_from_slice(&nonce);
    put_string(&mut frame, room)?;
    put_string(&mut frame, sender)?;
    frame.extend_from_slice(&(encrypted.len() as u32).to_be_bytes());
    frame.extend_from_slice(&encrypted);
    Ok(frame)
}

pub fn open(frame: &[u8], key: &[u8; 32]) -> Result<(String, String, u64, Vec<u8>)> {
    if frame.len() < 24 || &frame[..4] != MAGIC { bail!("invalid chat frame"); }
    let sequence = u64::from_be_bytes(frame[4..12].try_into()?);
    let nonce: [u8; 12] = frame[12..24].try_into()?;
    let mut at = 24;
    let room = take_string(frame, &mut at)?;
    let sender = take_string(frame, &mut at)?;
    if at + 4 > frame.len() { bail!("truncated chat frame"); }
    let length = u32::from_be_bytes(frame[at..at + 4].try_into()?) as usize;
    at += 4;
    if length > MAX_FRAME + 16 || at + length != frame.len() { bail!("invalid chat payload"); }
    let mut aad = Vec::new();
    put_string(&mut aad, &room)?;
    put_string(&mut aad, &sender)?;
    aad.extend_from_slice(&sequence.to_be_bytes());
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| anyhow::anyhow!("invalid key"))?;
    let text = cipher.decrypt(&Nonce::from(nonce), aes_gcm::aead::Payload { msg: &frame[at..], aad: &aad })?;
    Ok((room, sender, sequence, text))
}

fn put_string(out: &mut Vec<u8>, value: &str) -> Result<()> {
    let bytes = value.as_bytes();
    if bytes.len() > u16::MAX as usize { bail!("chat identifier too long"); }
    out.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
    out.extend_from_slice(bytes);
    Ok(())
}

fn take_string(input: &[u8], at: &mut usize) -> Result<String> {
    if *at + 2 > input.len() { bail!("truncated chat identifier"); }
    let length = u16::from_be_bytes(input[*at..*at + 2].try_into()?) as usize;
    *at += 2;
    if *at + length > input.len() { bail!("truncated chat identifier"); }
    let value = String::from_utf8(input[*at..*at + length].to_vec())?;
    *at += length;
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn round_trip() {
        let key = [7u8; 32];
        let frame = seal("room", "alice", 3, b"hello", &key).unwrap();
        let result = open(&frame, &key).unwrap();
        assert_eq!((result.0, result.1, result.2, result.3), ("room".into(), "alice".into(), 3, b"hello".to_vec()));
    }

    #[test]
    fn sealed_frame_hides_plaintext_and_rejects_tampering_or_wrong_key() {
        let key = [7u8; 32];
        let secret = "секретное сообщение".as_bytes();
        let frame = seal("room", "alice", 1, secret, &key).unwrap();
        assert!(!frame.windows(secret.len()).any(|window| window == secret));
        assert!(open(&frame, &[8u8; 32]).is_err());

        // Flip a ciphertext byte: GCM authentication must fail.
        let mut tampered = frame.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 0x01;
        assert!(open(&tampered, &key).is_err());

        // Same text sealed twice must not reuse the random nonce.
        let frame2 = seal("room", "alice", 1, secret, &key).unwrap();
        assert_ne!(frame[12..24], frame2[12..24]);
    }
}
