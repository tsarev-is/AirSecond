//! Client side of SRP-6a with the 3072-bit group and SHA-512.

use super::crypto::{random, sha512};
use anyhow::{Result, bail};
use num_bigint::BigUint;

const SIZE: usize = 384;
const USER: &[u8] = b"Pair-Setup";
const N_HEX: &[u8] = b"FFFFFFFFFFFFFFFFC90FDAA22168C234C4C6628B80DC1CD1\
29024E088A67CC74020BBEA63B139B22514A08798E3404DD\
EF9519B3CD3A431B302B0A6DF25F14374FE1356D6D51C245\
E485B576625E7EC6F44C42E9A637ED6B0BFF5CB6F406B7ED\
EE386BFB5A899FA5AE9F24117C4B1FE649286651ECE45B3D\
C2007CB8A163BF0598DA48361C55D39A69163FA8FD24CF5F\
83655D23DCA3AD961C62F356208552BB9ED529077096966D\
670C354E4ABC9804F1746C08CA18217C32905E462E36CE3B\
E39E772C180E86039B2783A2EC07A28FB5C55DF06F4C52C9\
DE2BCBF6955817183995497CEA956AE515D2261898FA0510\
15728E5A8AAAC42DAD33170D04507A33A85521ABDF1CBA64\
ECFB850458DBEF0A8AEA71575D060C7DB3970F85A6E1E4C7\
ABF5AE8CDB0933D71E8C94E04A25619DCEE3D2261AD2EE6B\
F12FFA06D98A0864D87602733EC86A64521F2B18177B200C\
BBE117577A615D6C770988C0BAD946E208E24FA074E5AB31\
43DB5BFCE0FD108E4B82D120A93AD2CAFFFFFFFFFFFFFFFF";

/// What the client sends in M3, and what it needs to check M4.
pub struct Proof {
    /// Session key K.
    pub key: [u8; 64],
    pub public: Vec<u8>,
    pub client: [u8; 64],
    pub server: [u8; 64],
}

fn group() -> (BigUint, BigUint) {
    let n = BigUint::parse_bytes(N_HEX, 16).expect("constant is valid hex");
    (n, BigUint::from(5u8))
}

fn pad(value: &[u8]) -> Vec<u8> {
    let mut out = vec![0; SIZE.saturating_sub(value.len())];
    out.extend(value);
    out
}

pub fn prove(code: &str, salt: &[u8], server_public: &[u8]) -> Result<Proof> {
    let secret: [u8; 32] = random();
    prove_with(code, salt, server_public, &secret)
}

fn prove_with(code: &str, salt: &[u8], server_public: &[u8], secret: &[u8]) -> Result<Proof> {
    let (n, g) = group();
    let b = BigUint::from_bytes_be(server_public);
    if &b % &n == BigUint::ZERO || b >= n {
        bail!("the receiver sent an invalid pairing key");
    }
    let a = BigUint::from_bytes_be(secret);
    let public = g.modpow(&a, &n).to_bytes_be();
    let server_natural = b.to_bytes_be();

    let x = BigUint::from_bytes_be(&sha512(&[salt, &sha512(&[USER, b":", code.as_bytes()])]));
    let k = BigUint::from_bytes_be(&sha512(&[&n.to_bytes_be(), &pad(&g.to_bytes_be())]));
    let u = BigUint::from_bytes_be(&sha512(&[&pad(&public), &pad(&server_natural)]));
    let base = (&b + &n - (k * g.modpow(&x, &n)) % &n) % &n;
    let shared = base.modpow(&(a + u * x), &n);

    let key = sha512(&[&shared.to_bytes_be()]);
    let mut group_hash = sha512(&[&n.to_bytes_be()]);
    for (left, right) in group_hash.iter_mut().zip(sha512(&[&g.to_bytes_be()])) {
        *left ^= right;
    }
    let client = sha512(&[&group_hash, &sha512(&[USER]), salt, &public, &server_natural, &key]);
    let server = sha512(&[&public, &client, &key]);
    Ok(Proof { key, public: pad(&public), client, server })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A server that knows only the verifier must reach the same key.
    #[test]
    fn agrees_with_an_independent_server() {
        let (n, g) = group();
        let salt = [9u8; 16];
        let x = BigUint::from_bytes_be(&sha512(&[&salt, &sha512(&[b"Pair-Setup:1234"])]));
        let verifier = g.modpow(&x, &n);
        let k = BigUint::from_bytes_be(&sha512(&[&n.to_bytes_be(), &pad(&g.to_bytes_be())]));
        let b = BigUint::from_bytes_be(&[5u8; 32]);
        let public = (k * &verifier + g.modpow(&b, &n)) % &n;

        let proof = prove("1234", &salt, &public.to_bytes_be()).unwrap();
        let a = BigUint::from_bytes_be(&proof.public);
        let u = BigUint::from_bytes_be(&sha512(&[&proof.public, &pad(&public.to_bytes_be())]));
        let shared = (a * verifier.modpow(&u, &n)).modpow(&b, &n);
        assert_eq!(proof.key, sha512(&[&shared.to_bytes_be()]));
    }

    #[test]
    fn rejects_a_degenerate_server_key() {
        assert!(prove("1234", &[1; 16], &[0; 384]).is_err());
        assert!(prove("1234", &[1; 16], &group().0.to_bytes_be()).is_err());
    }
}
