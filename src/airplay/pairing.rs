//! Pairing with a code from the receiver's screen, and proving both sides'
//! identity on every later connection.

use super::control::{Control, refusal};
use super::crypto::{Cipher, hkdf, label, random, uuid};
use super::info::Info;
use super::{srp, tlv};
use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::time::Duration;
use x25519_dalek::{PublicKey, StaticSecret};

const TYPE: &str = "application/octet-stream";
const ORIGINAL: &str = "3";
const SCREEN_CAPTURE: &str = "5";
/// `{"com.apple.ScreenCapture": true}`, which screen-capture pairing asks for.
const SCREEN_ACCESS: &[u8] = b"\xe1\x57com.apple.ScreenCapture\x01";
const BACKOFF: u8 = 3;

/// The long-term keys of one pairing. Whoever has them can use the receiver.
#[derive(Clone, Serialize, Deserialize)]
pub struct Pairing {
    /// Our name for ourselves.
    id: String,
    /// Our Ed25519 seed.
    seed: String,
    receiver_id: String,
    receiver_key: String,
}

impl std::fmt::Debug for Pairing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Pairing with {}", self.receiver_id)
    }
}

fn key(text: &str) -> Result<[u8; 32]> {
    let bytes = BASE64.decode(text).context("damaged pairing key")?;
    bytes.try_into().map_err(|_| anyhow!("damaged pairing key"))
}

/// The receiver has forgotten this computer, or the saved keys are not its own.
#[derive(Debug)]
pub struct NotPaired;

impl std::fmt::Display for NotPaired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the receiver does not accept the saved pairing, run `airsecond pair` again")
    }
}

impl std::error::Error for NotPaired {}

/// The user has mistyped the code.
#[derive(Debug)]
pub struct WrongCode;

impl std::fmt::Display for WrongCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the receiver does not accept this code")
    }
}

impl std::error::Error for WrongCode {}

/// The error code in a pairing reply, if there is one.
fn check(stage: &str, items: &HashMap<u8, Vec<u8>>) -> Result<()> {
    let Some(code) = items.get(&tlv::ERROR) else { return Ok(()) };
    let reason = match code.first() {
        Some(2) => "the code or the saved pairing is not accepted",
        Some(3) => "too many attempts, try again later",
        Some(4) => "it cannot remember more devices",
        Some(5) => "too many wrong codes, restart the receiver",
        Some(6 | 7) => "it is busy",
        _ => "unknown reason",
    };
    bail!("the receiver refused {stage}: {reason}")
}

fn accepted(items: &HashMap<u8, Vec<u8>>) -> Result<()> {
    if items.get(&tlv::ERROR).is_some_and(|code| code == &[2]) {
        return Err(NotPaired.into());
    }
    check("the connection", items)
}

fn field<'a>(items: &'a HashMap<u8, Vec<u8>>, tag: u8, what: &str) -> Result<&'a [u8]> {
    items.get(&tag).map(Vec::as_slice).with_context(|| format!("the receiver sent no {what}"))
}

fn verify(key: &[u8], message: &[u8], signature: &[u8]) -> Result<()> {
    let key: [u8; 32] = key.try_into().map_err(|_| anyhow!("invalid receiver key"))?;
    let signature = Signature::from_slice(signature).map_err(|_| anyhow!("invalid receiver signature"))?;
    VerifyingKey::from_bytes(&key)
        .and_then(|key| key.verify_strict(message, &signature))
        .map_err(|_| anyhow!("this is not the receiver that was paired"))
}

fn computer_name() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|name| name.trim().to_owned())
        .ok()
        .filter(|name| !name.is_empty() && name.chars().all(|c| c.is_ascii_graphic() || c == ' '))
        .unwrap_or_else(|| "Linux".into())
}

/// One attempt to pair. The code has to be on the screen before it is asked for.
pub struct Setup {
    id: String,
    name: String,
    kind: &'static str,
}

impl Setup {
    /// Makes the receiver show a code.
    pub fn show_code(control: &mut Control, info: &Info) -> Result<Self> {
        let kind = if info.prefers_original_pairing() { ORIGINAL } else { SCREEN_CAPTURE };
        let setup = Self { id: uuid(), name: computer_name(), kind };
        let mut headers = setup.headers();
        if kind == SCREEN_CAPTURE {
            headers.push(("X-Apple-SupportedPINLengths", "4"));
        }
        match control.request("POST", "/pair-pin-start", &headers, "", &[]) {
            // Some receivers report that the code is coming with this status.
            Err(error) if refusal(&error) != Some(453) => Err(error),
            _ => Ok(setup),
        }
    }

    fn headers(&self) -> Vec<(&str, &str)> {
        let mut headers = vec![("X-Apple-HKP", self.kind)];
        if self.kind != ORIGINAL {
            headers.extend([("X-Apple-Client-Name", &*self.name), ("X-Apple-Client-ID", &*self.id)]);
        }
        headers
    }

    fn send(&self, control: &mut Control, stage: &str, items: &[(u8, &[u8])]) -> Result<HashMap<u8, Vec<u8>>> {
        let reply = control.request("POST", "/pair-setup", &self.headers(), TYPE, &tlv::encode(items))?;
        let items = tlv::decode(&reply);
        check(stage, &items)?;
        Ok(items)
    }

    fn begin(&self, control: &mut Control) -> Result<HashMap<u8, Vec<u8>>> {
        for _ in 0..3 {
            let message = tlv::encode(&[(tlv::METHOD, &[0]), (tlv::STATE, &[1])]);
            let reply = control.request("POST", "/pair-setup", &self.headers(), TYPE, &message)?;
            let items = tlv::decode(&reply);
            if items.get(&tlv::ERROR).is_some_and(|code| code == &[BACKOFF]) {
                let wait = items.get(&tlv::RETRY_DELAY).and_then(|delay| delay.first()).copied().unwrap_or(1);
                std::thread::sleep(Duration::from_secs(wait.min(30).into()));
                continue;
            }
            check("pairing", &items)?;
            return Ok(items);
        }
        bail!("the receiver refused pairing: too many attempts, try again later")
    }

    pub fn finish(mut self, control: &mut Control, code: &str) -> Result<Pairing> {
        let offer = match self.begin(control) {
            // A receiver may advertise one pairing type and implement the other.
            Err(error) if refusal(&error).is_some() => {
                self.kind = if self.kind == ORIGINAL { SCREEN_CAPTURE } else { ORIGINAL };
                self.begin(control)?
            }
            other => other?,
        };
        let salt = field(&offer, tlv::SALT, "salt")?;
        let proof = srp::prove(code, salt, field(&offer, tlv::PUBLIC_KEY, "pairing key")?)?;
        let items: [(u8, &[u8]); 3] =
            [(tlv::STATE, &[3]), (tlv::PUBLIC_KEY, &proof.public), (tlv::PROOF, &proof.client)];
        let answer = control.request("POST", "/pair-setup", &self.headers(), TYPE, &tlv::encode(&items))?;
        let answer = tlv::decode(&answer);
        if answer.get(&tlv::ERROR).is_some_and(|code| code == &[2]) {
            return Err(WrongCode.into());
        }
        check("the code", &answer)?;
        if field(&answer, tlv::PROOF, "proof that it knows the code")? != proof.server {
            bail!("the receiver does not know the code it showed");
        }

        let seed: [u8; 32] = random();
        let signing = SigningKey::from_bytes(&seed);
        let public = signing.verifying_key().to_bytes();
        let session = Cipher::new(&hkdf(&proof.key, b"Pair-Setup-Encrypt-Salt", b"Pair-Setup-Encrypt-Info"));
        let sign = hkdf(&proof.key, b"Pair-Setup-Controller-Sign-Salt", b"Pair-Setup-Controller-Sign-Info");
        let signature = signing.sign(&[&sign, self.id.as_bytes(), &public].concat()).to_bytes();
        let mut identity: Vec<(u8, &[u8])> =
            vec![(tlv::IDENTIFIER, self.id.as_bytes()), (tlv::PUBLIC_KEY, &public), (tlv::SIGNATURE, &signature)];
        if self.kind == SCREEN_CAPTURE {
            identity.push((tlv::ACL, SCREEN_ACCESS));
        }
        let sealed = session.seal(label(b"PS-Msg05"), &tlv::encode(&identity), &[]);
        let answer = self.send(control, "this computer", &[(tlv::ENCRYPTED, &sealed), (tlv::STATE, &[5])])?;

        let sealed = field(&answer, tlv::ENCRYPTED, "identity")?;
        let theirs = tlv::decode(&session.open(label(b"PS-Msg06"), sealed, &[])?);
        let receiver_id = field(&theirs, tlv::IDENTIFIER, "identifier")?;
        let receiver_key = field(&theirs, tlv::PUBLIC_KEY, "long-term key")?;
        let sign = hkdf(&proof.key, b"Pair-Setup-Accessory-Sign-Salt", b"Pair-Setup-Accessory-Sign-Info");
        let signature = field(&theirs, tlv::SIGNATURE, "signature")?;
        verify(receiver_key, &[&sign, receiver_id, receiver_key].concat(), signature)?;
        Ok(Pairing {
            id: self.id,
            seed: BASE64.encode(seed),
            receiver_id: String::from_utf8_lossy(receiver_id).into_owned(),
            receiver_key: BASE64.encode(receiver_key),
        })
    }
}

impl Pairing {
    /// Proves both identities, encrypts the connection and returns the secret
    /// that protects the rest of the session.
    pub fn connect(&self, control: &mut Control, info: &Info) -> Result<[u8; 32]> {
        let name = computer_name();
        let mut headers = vec![];
        if info.prefers_original_pairing() {
            headers.push(("X-Apple-HKP", ORIGINAL));
        } else {
            headers.extend([
                ("X-Apple-HKP", SCREEN_CAPTURE),
                ("X-Apple-Client-Name", &*name),
                ("X-Apple-Client-ID", &*self.id),
            ]);
        }
        if info.paired_device_keys() {
            headers.push(("X-Apple-PD", "1"));
        }

        let private = StaticSecret::from(random::<32>());
        let public = PublicKey::from(&private).to_bytes();
        let hello = tlv::encode(&[(tlv::STATE, &[1]), (tlv::PUBLIC_KEY, &public)]);
        let reply = tlv::decode(&control.request("POST", "/pair-verify", &headers, TYPE, &hello)?);
        accepted(&reply)?;
        let theirs: [u8; 32] = field(&reply, tlv::PUBLIC_KEY, "session key")?
            .try_into()
            .map_err(|_| anyhow!("invalid session key from the receiver"))?;
        let shared = private.diffie_hellman(&PublicKey::from(theirs));
        if !shared.was_contributory() {
            bail!("invalid session key from the receiver");
        }
        let shared = shared.to_bytes();
        let session = Cipher::new(&hkdf(&shared, b"Pair-Verify-Encrypt-Salt", b"Pair-Verify-Encrypt-Info"));

        let sealed = field(&reply, tlv::ENCRYPTED, "proof of its identity")?;
        let proof = tlv::decode(&session.open(label(b"PV-Msg02"), sealed, &[])?);
        let id = field(&proof, tlv::IDENTIFIER, "identifier")?;
        if id != self.receiver_id.as_bytes() {
            bail!("this is not the receiver that was paired");
        }
        let signature = field(&proof, tlv::SIGNATURE, "signature")?;
        verify(&key(&self.receiver_key)?, &[&theirs, id, &public].concat(), signature)?;

        let signing = SigningKey::from_bytes(&key(&self.seed)?);
        let signature = signing.sign(&[&public, self.id.as_bytes(), &theirs].concat()).to_bytes();
        let ours = tlv::encode(&[(tlv::IDENTIFIER, self.id.as_bytes()), (tlv::SIGNATURE, &signature)]);
        let sealed = session.seal(label(b"PV-Msg03"), &ours, &[]);
        let last = tlv::encode(&[(tlv::STATE, &[3]), (tlv::ENCRYPTED, &sealed)]);
        let reply = tlv::decode(&control.request("POST", "/pair-verify", &headers, TYPE, &last)?);
        accepted(&reply)?;
        if field(&reply, tlv::STATE, "confirmation")? != [4] {
            bail!("the receiver did not confirm the pairing");
        }
        control.encrypt(&shared)?;
        Ok(shared)
    }
}
