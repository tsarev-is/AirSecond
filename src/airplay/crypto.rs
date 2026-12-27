//! Small wrappers around the primitives AirPlay uses.

use anyhow::{Result, anyhow};
use chacha20poly1305::ChaCha20Poly1305;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use hkdf::Hkdf;
use sha2::{Digest, Sha512};

/// Length of the authentication tag that follows every sealed message.
pub const TAG: usize = 16;

pub fn random<const N: usize>() -> [u8; N] {
    let mut bytes = [0u8; N];
    let mut filled = 0;
    while filled < N {
        // SAFETY: the pointer and length describe the unfilled part of `bytes`.
        let n = unsafe { libc::getrandom(bytes[filled..].as_mut_ptr().cast(), N - filled, 0) };
        if n > 0 {
            filled += n as usize;
        }
    }
    bytes
}

pub fn uuid() -> String {
    let mut b: [u8; 16] = random();
    b[6] = b[6] & 0x0f | 0x40;
    b[8] = b[8] & 0x3f | 0x80;
    let hex: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..])
}

pub fn sha512(parts: &[&[u8]]) -> [u8; 64] {
    let mut hash = Sha512::new();
    for part in parts {
        hash.update(part);
    }
    hash.finalize().into()
}

pub fn hkdf(secret: &[u8], salt: &[u8], info: &[u8]) -> [u8; 32] {
    let mut key = [0u8; 32];
    Hkdf::<Sha512>::new(Some(salt), secret).expand(info, &mut key).expect("32 bytes is a valid HKDF length");
    key
}

/// ChaCha20-Poly1305 with one key. Nonces are either text labels or counters.
pub struct Cipher(ChaCha20Poly1305);

impl Cipher {
    pub fn new(key: &[u8; 32]) -> Self {
        Self(ChaCha20Poly1305::new(&(*key).into()))
    }

    pub fn seal(&self, nonce: [u8; 12], plain: &[u8], aad: &[u8]) -> Vec<u8> {
        self.0.encrypt(&nonce.into(), Payload { msg: plain, aad }).expect("message is far below the cipher's limit")
    }

    pub fn open(&self, nonce: [u8; 12], sealed: &[u8], aad: &[u8]) -> Result<Vec<u8>> {
        self.0
            .decrypt(&nonce.into(), Payload { msg: sealed, aad })
            .map_err(|_| anyhow!("message failed authentication"))
    }
}

/// Nonce of a numbered message.
pub fn counter(n: u64) -> [u8; 12] {
    let mut nonce = [0u8; 12];
    nonce[4..].copy_from_slice(&n.to_le_bytes());
    nonce
}

/// Nonce of a pairing message, such as `PS-Msg05`.
pub fn label(text: &[u8; 8]) -> [u8; 12] {
    let mut nonce = [0u8; 12];
    nonce[4..].copy_from_slice(text);
    nonce
}
