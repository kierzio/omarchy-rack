//! Optional RAOP authentication and stream encryption.
//!
//! Apple senders expect an AirPort Express RSA key. airbeam does not ship one;
//! these functions work with whatever key the user supplies.

use aes::cipher::{block_padding::NoPadding, BlockDecryptMut, KeyIvInit};
use anyhow::{bail, Context, Result};
use base64::engine::{general_purpose::GeneralPurpose, DecodePaddingMode, GeneralPurposeConfig};
use base64::{alphabet, Engine};
use rsa::pkcs1::DecodeRsaPrivateKey;
use rsa::pkcs8::DecodePrivateKey;
use rsa::{Oaep, Pkcs1v15Sign, RsaPrivateKey};
use std::net::IpAddr;

const BASE64: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    GeneralPurposeConfig::new()
        .with_decode_padding_mode(DecodePaddingMode::Indifferent)
        .with_decode_allow_trailing_bits(true)
        .with_encode_padding(false),
);

/// Apple omits base64 padding, so accept either form.
pub fn decode_base64(text: &str) -> Result<Vec<u8>> {
    BASE64.decode(text.trim()).context("invalid base64")
}

pub fn encode_base64(bytes: &[u8]) -> String {
    BASE64.encode(bytes)
}

pub fn load_key(pem: &str) -> Result<RsaPrivateKey> {
    RsaPrivateKey::from_pkcs1_pem(pem)
        .or_else(|_| RsaPrivateKey::from_pkcs8_pem(pem))
        .context("not an unencrypted PEM RSA private key")
}

/// The `Apple-Response` value proving possession of the key.
pub fn apple_response(key: &RsaPrivateKey, challenge: &str, local_ip: IpAddr, mac: [u8; 6]) -> Result<String> {
    let mut data = decode_base64(challenge)?;
    if data.len() != 16 {
        bail!("Apple-Challenge must be 16 bytes");
    }
    match local_ip.to_canonical() {
        IpAddr::V4(ip) => data.extend_from_slice(&ip.octets()),
        IpAddr::V6(ip) => data.extend_from_slice(&ip.octets()),
    }
    data.extend_from_slice(&mac);
    data.resize(data.len().max(32), 0);
    let signature = key.sign(Pkcs1v15Sign::new_unprefixed(), &data).context("signing challenge")?;
    Ok(encode_base64(&signature))
}

pub fn unwrap_aes_key(key: &RsaPrivateKey, wrapped: &[u8]) -> Result<[u8; 16]> {
    let plain = key
        .decrypt(Oaep::new::<sha1::Sha1>(), wrapped)
        .context("cannot decrypt the stream key with this RSA key")?;
    plain.try_into().ok().context("stream key must be 16 bytes")
}

/// RAOP encrypts only whole AES-CBC blocks, restarting from the IV in every packet.
pub fn decrypt_payload(key: &[u8; 16], iv: &[u8; 16], payload: &mut [u8]) {
    let whole = payload.len() - payload.len() % 16;
    let cipher = cbc::Decryptor::<aes::Aes128>::new(key.into(), iv.into());
    // Cannot fail: the length is a multiple of the block size.
    let _ = cipher.decrypt_padded_mut::<NoPadding>(&mut payload[..whole]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use aes::cipher::BlockEncryptMut;
    use rsa::RsaPublicKey;

    #[test]
    fn challenge_and_key_wrap_round_trip() {
        let mut rng = rand::thread_rng();
        let key = RsaPrivateKey::new(&mut rng, 2048).unwrap();
        let public = RsaPublicKey::from(&key);
        let ip: IpAddr = "::ffff:192.168.1.2".parse().unwrap();
        let response = apple_response(&key, &encode_base64(&[7; 16]), ip, [1, 2, 3, 4, 5, 6]).unwrap();
        let mut signed = vec![7u8; 16];
        signed.extend([192, 168, 1, 2, 1, 2, 3, 4, 5, 6]);
        signed.resize(32, 0);
        public
            .verify(Pkcs1v15Sign::new_unprefixed(), &signed, &decode_base64(&response).unwrap())
            .unwrap();
        assert!(apple_response(&key, "AAAA", ip, [0; 6]).is_err());

        let wrapped = public.encrypt(&mut rng, Oaep::new::<sha1::Sha1>(), &[9u8; 16]).unwrap();
        assert_eq!(unwrap_aes_key(&key, &wrapped).unwrap(), [9; 16]);
        assert!(unwrap_aes_key(&key, &[0; 256]).is_err());
    }

    #[test]
    fn decrypts_whole_blocks_and_keeps_tail() {
        let (key, iv) = ([1u8; 16], [2u8; 16]);
        let plain: Vec<u8> = (0..37).collect();
        let mut data = plain.clone();
        cbc::Encryptor::<aes::Aes128>::new(&key.into(), &iv.into())
            .encrypt_padded_mut::<NoPadding>(&mut data[..32], 32)
            .unwrap();
        assert_ne!(data, plain);
        decrypt_payload(&key, &iv, &mut data);
        assert_eq!(data, plain);
    }
}
