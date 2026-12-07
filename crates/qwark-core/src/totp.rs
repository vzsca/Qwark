use ring::{
    hmac,
    rand::{SecureRandom, SystemRandom},
};

const BASE32: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
const SECRET_BYTES: usize = 20;

#[derive(Debug)]
pub(crate) enum TotpError {
    Random,
}

pub(crate) fn generate_secret() -> Result<Vec<u8>, TotpError> {
    let mut secret = vec![0_u8; SECRET_BYTES];
    SystemRandom::new()
        .fill(&mut secret)
        .map_err(|_| TotpError::Random)?;
    Ok(secret)
}

pub(crate) fn encode_secret(secret: &[u8]) -> String {
    let mut output = String::new();
    let mut buffer = 0_u32;
    let mut bits = 0_u8;
    for byte in secret {
        buffer = (buffer << 8) | u32::from(*byte);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            output.push(BASE32[((buffer >> bits) & 31) as usize] as char);
        }
    }
    if bits > 0 {
        output.push(BASE32[((buffer << (5 - bits)) & 31) as usize] as char);
    }
    output
}

pub(crate) fn provisioning_uri(username: &str, secret: &[u8]) -> String {
    let encoded = encode_secret(secret);
    let account = username
        .bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'-' => {
                (byte as char).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect::<String>();
    format!(
        "otpauth://totp/Qwark:{account}?secret={encoded}&issuer=Qwark&algorithm=SHA1&digits=6&period=30"
    )
}

pub(crate) fn verify(secret: &[u8], supplied: &str, unix_seconds: u64) -> bool {
    if supplied.len() != 6 || !supplied.bytes().all(|byte| byte.is_ascii_digit()) {
        return false;
    }
    let current = unix_seconds / 30;
    [-1_i64, 0, 1].into_iter().any(|offset| {
        let counter = if offset < 0 {
            current.saturating_sub(offset.unsigned_abs())
        } else {
            current.saturating_add(offset as u64)
        };
        constant_time_eq(code_at(secret, counter).as_bytes(), supplied.as_bytes())
    })
}

pub(crate) fn code_at(secret: &[u8], counter: u64) -> String {
    let key = hmac::Key::new(hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, secret);
    let digest = hmac::sign(&key, &counter.to_be_bytes());
    let bytes = digest.as_ref();
    let offset = usize::from(bytes[bytes.len() - 1] & 0x0f);
    let binary = (u32::from(bytes[offset] & 0x7f) << 24)
        | (u32::from(bytes[offset + 1]) << 16)
        | (u32::from(bytes[offset + 2]) << 8)
        | u32::from(bytes[offset + 3]);
    format!("{:06}", binary % 1_000_000)
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .fold(0_u8, |diff, (a, b)| diff | (a ^ b))
            == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_rfc_6238_sha1_test_vector() {
        let secret = b"12345678901234567890";
        assert_eq!(code_at(secret, 1), "287082");
        assert!(verify(secret, "287082", 30));
        assert!(!verify(secret, "287083", 30));
    }

    #[test]
    fn base32_encoding_matches_known_value() {
        assert_eq!(encode_secret(b"foo"), "MZXW6");
    }
}
