//! Versioned, authenticated streaming encryption for portable backup payloads.
//!
//! The encrypted envelope deliberately exposes only fixed-size chunk boundaries.
//! File names and backup manifests belong inside the encrypted plaintext stream.

use std::io::{self, Read, Write};

use ring::{
    aead::{self, Aad, LessSafeKey, Nonce, UnboundKey},
    pbkdf2,
    rand::{SecureRandom, SystemRandom},
};

const MAGIC: &[u8; 8] = b"QWARKENC";
const VERSION: u8 = 1;
const KDF_ID_PBKDF2_SHA256: u8 = 1;
const AEAD_ID_AES_256_GCM: u8 = 1;
const ITERATIONS: u32 = 600_000;
const SALT_LEN: usize = 16;
const NONCE_PREFIX_LEN: usize = 4;
const NONCE_LEN: usize = 12;
const CHUNK_SIZE: usize = 64 * 1024;
const TAG_LEN: usize = 16;
const HEADER_LEN: usize = 8 + 1 + 1 + 1 + 4 + SALT_LEN + NONCE_PREFIX_LEN;
const MAX_PASSWORD_LEN: usize = 1024;

#[derive(Debug, thiserror::Error)]
pub enum CryptoBackupError {
    #[error("backup encryption I/O failed: {0}")]
    Io(#[from] io::Error),
    #[error("invalid encrypted backup envelope")]
    InvalidEnvelope,
    #[error("backup authentication failed (wrong password or modified data)")]
    Authentication,
    #[error("secure random generator unavailable")]
    Random,
    #[error("password must contain between 12 and 1024 bytes")]
    InvalidPassword,
}

/// Encrypts a stream into a versioned envelope. Memory use is bounded to one
/// 64 KiB plaintext chunk plus its authentication tag.
pub fn encrypt<R: Read, W: Write>(
    mut input: R,
    mut output: W,
    password: &[u8],
) -> Result<(), CryptoBackupError> {
    validate_password(password)?;
    let rng = SystemRandom::new();
    let mut salt = [0u8; SALT_LEN];
    let mut nonce_prefix = [0u8; NONCE_PREFIX_LEN];
    rng.fill(&mut salt).map_err(|_| CryptoBackupError::Random)?;
    rng.fill(&mut nonce_prefix)
        .map_err(|_| CryptoBackupError::Random)?;

    let mut header = [0u8; HEADER_LEN];
    header[..8].copy_from_slice(MAGIC);
    header[8] = VERSION;
    header[9] = KDF_ID_PBKDF2_SHA256;
    header[10] = AEAD_ID_AES_256_GCM;
    header[11..15].copy_from_slice(&ITERATIONS.to_be_bytes());
    header[15..15 + SALT_LEN].copy_from_slice(&salt);
    header[15 + SALT_LEN..].copy_from_slice(&nonce_prefix);
    output.write_all(&header)?;

    let key = derive_key(password, &salt, ITERATIONS)?;
    // Authenticate the header even for an empty payload. The all-ones counter
    // is reserved exclusively for this one-time envelope authentication tag.
    let header_aad = chunk_aad(&header, u64::MAX, u32::MAX);
    let mut header_tag = Vec::new();
    key.seal_in_place_append_tag(
        chunk_nonce(&nonce_prefix, u64::MAX),
        Aad::from(header_aad.as_slice()),
        &mut header_tag,
    )
    .map_err(|_| CryptoBackupError::Authentication)?;
    output.write_all(&header_tag)?;
    let mut buffer = vec![0u8; CHUNK_SIZE];
    let mut counter = 0u64;
    loop {
        let mut used = 0usize;
        while used < buffer.len() {
            match input.read(&mut buffer[used..])? {
                0 => break,
                read => used += read,
            }
        }
        if used == 0 {
            break;
        }
        let length = u32::try_from(used).map_err(|_| CryptoBackupError::InvalidEnvelope)?;
        let aad = chunk_aad(&header, counter, length);
        let nonce = chunk_nonce(&nonce_prefix, counter);
        let mut encrypted = buffer[..used].to_vec();
        key.seal_in_place_append_tag(nonce, Aad::from(aad.as_slice()), &mut encrypted)
            .map_err(|_| CryptoBackupError::Authentication)?;
        output.write_all(&length.to_be_bytes())?;
        output.write_all(&encrypted)?;
        counter = counter
            .checked_add(1)
            .ok_or(CryptoBackupError::InvalidEnvelope)?;
    }
    // An explicit terminator distinguishes a complete stream from truncation.
    output.write_all(&0u32.to_be_bytes())?;
    output.flush()?;
    Ok(())
}

/// Decrypts and authenticates a complete envelope. No plaintext from a chunk
/// is written until that chunk's AES-GCM tag has been verified.
pub fn decrypt<R: Read, W: Write>(
    mut input: R,
    mut output: W,
    password: &[u8],
) -> Result<(), CryptoBackupError> {
    validate_password(password)?;
    let mut header = [0u8; HEADER_LEN];
    input.read_exact(&mut header).map_err(map_truncated)?;
    if &header[..8] != MAGIC
        || header[8] != VERSION
        || header[9] != KDF_ID_PBKDF2_SHA256
        || header[10] != AEAD_ID_AES_256_GCM
    {
        return Err(CryptoBackupError::InvalidEnvelope);
    }
    let iterations = u32::from_be_bytes(header[11..15].try_into().expect("fixed header slice"));
    // The KDF work factor is fixed for v1. Reject attacker-controlled values
    // rather than allowing a crafted file to request unbounded CPU work.
    if iterations != ITERATIONS {
        return Err(CryptoBackupError::InvalidEnvelope);
    }
    let mut salt = [0u8; SALT_LEN];
    salt.copy_from_slice(&header[15..15 + SALT_LEN]);
    let mut nonce_prefix = [0u8; NONCE_PREFIX_LEN];
    nonce_prefix.copy_from_slice(&header[15 + SALT_LEN..]);
    let key = derive_key(password, &salt, iterations)?;
    let mut header_tag = vec![0u8; TAG_LEN];
    input.read_exact(&mut header_tag).map_err(map_truncated)?;
    let header_aad = chunk_aad(&header, u64::MAX, u32::MAX);
    key.open_in_place(
        chunk_nonce(&nonce_prefix, u64::MAX),
        Aad::from(header_aad.as_slice()),
        &mut header_tag,
    )
    .map_err(|_| CryptoBackupError::Authentication)?;
    let mut counter = 0u64;

    loop {
        let mut length_bytes = [0u8; 4];
        input.read_exact(&mut length_bytes).map_err(map_truncated)?;
        let length = u32::from_be_bytes(length_bytes) as usize;
        if length == 0 {
            let mut trailing = [0u8; 1];
            if input.read(&mut trailing)? != 0 {
                return Err(CryptoBackupError::InvalidEnvelope);
            }
            output.flush()?;
            return Ok(());
        }
        if length > CHUNK_SIZE {
            return Err(CryptoBackupError::InvalidEnvelope);
        }
        let mut encrypted = vec![0u8; length + TAG_LEN];
        input.read_exact(&mut encrypted).map_err(map_truncated)?;
        let aad = chunk_aad(&header, counter, length as u32);
        let nonce = chunk_nonce(&nonce_prefix, counter);
        let plaintext = key
            .open_in_place(nonce, Aad::from(aad.as_slice()), &mut encrypted)
            .map_err(|_| CryptoBackupError::Authentication)?;
        output.write_all(plaintext)?;
        counter = counter
            .checked_add(1)
            .ok_or(CryptoBackupError::InvalidEnvelope)?;
    }
}

fn validate_password(password: &[u8]) -> Result<(), CryptoBackupError> {
    if !(12..=MAX_PASSWORD_LEN).contains(&password.len()) {
        return Err(CryptoBackupError::InvalidPassword);
    }
    Ok(())
}

fn derive_key(
    password: &[u8],
    salt: &[u8; SALT_LEN],
    iterations: u32,
) -> Result<LessSafeKey, CryptoBackupError> {
    let mut material = [0u8; 32];
    pbkdf2::derive(
        pbkdf2::PBKDF2_HMAC_SHA256,
        std::num::NonZeroU32::new(iterations).expect("nonzero KDF work factor"),
        salt,
        password,
        &mut material,
    );
    let unbound = UnboundKey::new(&aead::AES_256_GCM, &material)
        .map_err(|_| CryptoBackupError::Authentication)?;
    material.fill(0);
    Ok(LessSafeKey::new(unbound))
}

fn chunk_nonce(prefix: &[u8; NONCE_PREFIX_LEN], counter: u64) -> Nonce {
    let mut nonce = [0u8; NONCE_LEN];
    nonce[..NONCE_PREFIX_LEN].copy_from_slice(prefix);
    nonce[NONCE_PREFIX_LEN..].copy_from_slice(&counter.to_be_bytes());
    Nonce::assume_unique_for_key(nonce)
}

fn chunk_aad(header: &[u8; HEADER_LEN], counter: u64, length: u32) -> Vec<u8> {
    let mut aad = Vec::with_capacity(HEADER_LEN + 12);
    aad.extend_from_slice(header);
    aad.extend_from_slice(&counter.to_be_bytes());
    aad.extend_from_slice(&length.to_be_bytes());
    aad
}

fn map_truncated(error: io::Error) -> CryptoBackupError {
    if error.kind() == io::ErrorKind::UnexpectedEof {
        CryptoBackupError::InvalidEnvelope
    } else {
        CryptoBackupError::Io(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PASSWORD: &[u8] = b"correct horse battery staple";

    #[test]
    fn round_trip_streams_empty_small_and_multi_chunk_payloads() {
        for payload in [
            Vec::new(),
            b"qwark backup".to_vec(),
            (0..(CHUNK_SIZE * 3 + 137))
                .map(|index| (index % 251) as u8)
                .collect(),
        ] {
            let mut encrypted = Vec::new();
            encrypt(payload.as_slice(), &mut encrypted, PASSWORD).unwrap();
            let mut decrypted = Vec::new();
            decrypt(encrypted.as_slice(), &mut decrypted, PASSWORD).unwrap();
            assert_eq!(decrypted, payload);
        }
    }

    #[test]
    fn wrong_password_and_modified_ciphertext_are_rejected() {
        let mut encrypted = Vec::new();
        encrypt(b"private backup".as_slice(), &mut encrypted, PASSWORD).unwrap();
        assert!(matches!(
            decrypt(encrypted.as_slice(), Vec::new(), b"another secure password"),
            Err(CryptoBackupError::Authentication)
        ));

        let last = encrypted.len() - 5;
        encrypted[last] ^= 0x40;
        assert!(matches!(
            decrypt(encrypted.as_slice(), Vec::new(), PASSWORD),
            Err(CryptoBackupError::Authentication)
        ));
    }

    #[test]
    fn header_is_authenticated_even_for_empty_payloads() {
        let mut encrypted = Vec::new();
        encrypt(&b""[..], &mut encrypted, PASSWORD).unwrap();
        encrypted[15] ^= 0x01;
        assert!(matches!(
            decrypt(encrypted.as_slice(), Vec::new(), PASSWORD),
            Err(CryptoBackupError::Authentication)
        ));
    }

    #[test]
    fn truncation_and_trailing_data_are_rejected() {
        let mut encrypted = Vec::new();
        encrypt(b"payload".as_slice(), &mut encrypted, PASSWORD).unwrap();
        encrypted.pop();
        assert!(matches!(
            decrypt(encrypted.as_slice(), Vec::new(), PASSWORD),
            Err(CryptoBackupError::InvalidEnvelope)
        ));

        let mut encrypted = Vec::new();
        encrypt(b"payload".as_slice(), &mut encrypted, PASSWORD).unwrap();
        encrypted.push(1);
        assert!(matches!(
            decrypt(encrypted.as_slice(), Vec::new(), PASSWORD),
            Err(CryptoBackupError::InvalidEnvelope)
        ));
    }

    #[test]
    fn rejects_invalid_password_lengths_and_untrusted_kdf_cost() {
        assert!(matches!(
            encrypt(&b"data"[..], Vec::new(), b"short"),
            Err(CryptoBackupError::InvalidPassword)
        ));
        let mut encrypted = Vec::new();
        encrypt(&b"data"[..], &mut encrypted, PASSWORD).unwrap();
        encrypted[11..15].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(matches!(
            decrypt(encrypted.as_slice(), Vec::new(), PASSWORD),
            Err(CryptoBackupError::InvalidEnvelope)
        ));
    }
}
