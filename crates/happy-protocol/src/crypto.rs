//! Happy encryption, byte-compatible with `happy-cli/src/api/encryption.ts`.
//!
//! - **legacy**: NaCl secretbox (XSalsa20-Poly1305), `nonce[24] || ct || tag[16]` (tweetnacl layout:
//!   tag first inside the box). One account-wide 32-byte `secret`.
//! - **dataKey**: AES-256-GCM, `0x00 || nonce[12] || ct || tag[16]`, no AAD. Random 32-byte key per
//!   session/machine, wrapped for the account content public key with [`wrap_data_key`].
//!
//! JSON helpers serialize like `JSON.stringify` (UTF-8, compact). An absent value (`undefined` in
//! JS) is encrypted by TS as a 0-byte plaintext; [`decrypt_json`] maps that to `None` just as TS
//! decrypt fails on it.

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce as GcmNonce};
use crypto_box::aead::OsRng;
use crypto_box::{PublicKey, SalsaBox, SecretKey};
use crypto_secretbox::XSalsa20Poly1305;
use ed25519_dalek::{Signer, SigningKey};
use hmac::{Hmac, Mac};
use rand::RngCore;
use serde::de::DeserializeOwned;
use serde::Serialize;
use sha2::{Digest, Sha512};

use crate::b64;

pub const KEY_LEN: usize = 32;
const SECRETBOX_NONCE: usize = 24;
const GCM_NONCE: usize = 12;
const TAG: usize = 16;

/// Which encryption scheme a key belongs to (`encryptionVariant` on the wire).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Variant {
    Legacy,
    DataKey,
}

impl Variant {
    pub fn as_str(self) -> &'static str {
        match self {
            Variant::Legacy => "legacy",
            Variant::DataKey => "dataKey",
        }
    }
}

/// A symmetric key together with its variant.
#[derive(Clone, PartialEq, Eq)]
pub struct EncryptionKey {
    pub key: [u8; KEY_LEN],
    pub variant: Variant,
}

impl std::fmt::Debug for EncryptionKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EncryptionKey").field("variant", &self.variant).finish_non_exhaustive()
    }
}

impl EncryptionKey {
    pub fn new(key: [u8; KEY_LEN], variant: Variant) -> Self {
        Self { key, variant }
    }

    /// A fresh random dataKey (what `api.ts` does for every new session).
    pub fn random_data_key() -> Self {
        Self { key: random_array(), variant: Variant::DataKey }
    }

    pub fn encrypt_bytes(&self, plaintext: &[u8]) -> Vec<u8> {
        match self.variant {
            Variant::Legacy => secretbox_seal(&self.key, plaintext),
            Variant::DataKey => gcm_seal(&self.key, plaintext),
        }
    }

    pub fn decrypt_bytes(&self, bundle: &[u8]) -> Option<Vec<u8>> {
        match self.variant {
            Variant::Legacy => secretbox_open(&self.key, bundle),
            Variant::DataKey => gcm_open(&self.key, bundle),
        }
    }

    /// `encrypt(key, variant, value)` from TS.
    pub fn encrypt_json<T: Serialize + ?Sized>(&self, value: &T) -> Vec<u8> {
        self.encrypt_bytes(&serde_json::to_vec(value).expect("serializable"))
    }

    /// `decrypt(key, variant, bundle)` from TS. `None` on auth failure or invalid JSON.
    pub fn decrypt_json<T: DeserializeOwned>(&self, bundle: &[u8]) -> Option<T> {
        serde_json::from_slice(&self.decrypt_bytes(bundle)?).ok()
    }

    /// `encodeBase64(encrypt(...))`: the form used in every wire field.
    pub fn encrypt_b64<T: Serialize + ?Sized>(&self, value: &T) -> String {
        b64::encode(&self.encrypt_json(value))
    }

    pub fn decrypt_b64<T: DeserializeOwned>(&self, data: &str) -> Option<T> {
        self.decrypt_json(&b64::decode(data).ok()?)
    }
}

/// TS: `encryptLegacy` / `encryptBlob`.
pub fn secretbox_seal(key: &[u8; KEY_LEN], plaintext: &[u8]) -> Vec<u8> {
    let nonce: [u8; SECRETBOX_NONCE] = random_array();
    let cipher = XSalsa20Poly1305::new(key.into());
    let ct = cipher.encrypt(&nonce.into(), plaintext).expect("secretbox encrypt");
    [nonce.as_slice(), &ct].concat()
}

/// TS: `decryptLegacy` (bytes) / `decryptBlob`.
pub fn secretbox_open(key: &[u8; KEY_LEN], bundle: &[u8]) -> Option<Vec<u8>> {
    if bundle.len() < SECRETBOX_NONCE + TAG {
        return None;
    }
    let (nonce, ct) = bundle.split_at(SECRETBOX_NONCE);
    let nonce: [u8; SECRETBOX_NONCE] = nonce.try_into().ok()?;
    XSalsa20Poly1305::new(key.into()).decrypt(&nonce.into(), ct).ok()
}

fn gcm_seal(key: &[u8; KEY_LEN], plaintext: &[u8]) -> Vec<u8> {
    let nonce: [u8; GCM_NONCE] = random_array();
    let ct = Aes256Gcm::new(key.into()).encrypt(GcmNonce::from_slice(&nonce), plaintext).expect("gcm encrypt");
    let mut out = Vec::with_capacity(1 + GCM_NONCE + ct.len());
    out.push(0);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ct); // aes-gcm appends the 16-byte tag, same as TS
    out
}

fn gcm_open(key: &[u8; KEY_LEN], bundle: &[u8]) -> Option<Vec<u8>> {
    if bundle.first() != Some(&0) || bundle.len() < 1 + GCM_NONCE + TAG {
        return None;
    }
    let nonce = GcmNonce::from_slice(&bundle[1..1 + GCM_NONCE]);
    Aes256Gcm::new(key.into()).decrypt(nonce, &bundle[1 + GCM_NONCE..]).ok()
}

/// TS: `libsodiumEncryptForPublicKey`. `ephPub[32] || nonce[24] || box(data)`.
pub fn seal_for_public_key(data: &[u8], recipient_public_key: &[u8; 32]) -> Vec<u8> {
    let eph = SecretKey::generate(&mut OsRng);
    let nonce: [u8; SECRETBOX_NONCE] = random_array();
    let sbox = SalsaBox::new(&PublicKey::from(*recipient_public_key), &eph);
    let ct = sbox.encrypt(&nonce.into(), data).expect("box encrypt");
    [eph.public_key().as_bytes().as_slice(), &nonce, &ct].concat()
}

/// Inverse of [`seal_for_public_key`], for the holder of the recipient secret key.
pub fn open_sealed(bundle: &[u8], recipient_secret_key: &[u8; 32]) -> Option<Vec<u8>> {
    if bundle.len() < 32 + SECRETBOX_NONCE + TAG {
        return None;
    }
    let eph: [u8; 32] = bundle[..32].try_into().ok()?;
    let nonce: [u8; SECRETBOX_NONCE] = bundle[32..32 + SECRETBOX_NONCE].try_into().ok()?;
    let sbox = SalsaBox::new(&PublicKey::from(eph), &SecretKey::from(*recipient_secret_key));
    sbox.decrypt(&nonce.into(), &bundle[32 + SECRETBOX_NONCE..]).ok()
}

/// The `dataEncryptionKey` field for sessions and machines: `0x00 || seal(key)` (api.ts:49-52).
pub fn wrap_data_key(key: &[u8; KEY_LEN], content_public_key: &[u8; 32]) -> Vec<u8> {
    let mut out = vec![0u8];
    out.extend(seal_for_public_key(key, content_public_key));
    out
}

/// Inverse of [`wrap_data_key`] (app side, or tests).
pub fn unwrap_data_key(wrapped: &[u8], content_secret_key: &[u8; 32]) -> Option<[u8; KEY_LEN]> {
    if wrapped.first() != Some(&0) {
        return None;
    }
    open_sealed(&wrapped[1..], content_secret_key)?.try_into().ok()
}

/// TS: `libsodiumPublicKeyFromSecretKey(seed)`: X25519 public key of `sha512(seed)[..32]`.
pub fn content_public_key_from_seed(seed: &[u8]) -> [u8; 32] {
    *SecretKey::from(content_secret_key_from_seed(seed)).public_key().as_bytes()
}

/// The X25519 secret matching [`content_public_key_from_seed`].
pub fn content_secret_key_from_seed(seed: &[u8]) -> [u8; 32] {
    Sha512::digest(seed)[..32].try_into().unwrap()
}

/// Result of [`auth_challenge`], posted to `POST /v1/auth`.
#[derive(Debug, Clone)]
pub struct AuthChallenge {
    pub challenge: [u8; 32],
    pub public_key: [u8; 32],
    pub signature: [u8; 64],
}

/// TS: `authChallenge(secret)`: ed25519 keypair from the 32-byte seed, detached signature over
/// 32 random bytes.
pub fn auth_challenge(secret: &[u8; 32]) -> AuthChallenge {
    let sk = SigningKey::from_bytes(secret);
    let challenge: [u8; 32] = random_array();
    AuthChallenge { challenge, public_key: sk.verifying_key().to_bytes(), signature: sk.sign(&challenge).to_bytes() }
}

/// TS: `deriveKey(master, usage, path)` (utils/deriveKey.ts): HMAC-SHA512 key tree.
pub fn derive_key(master: &[u8], usage: &str, path: &[&str]) -> [u8; 32] {
    let i = hmac_sha512(format!("{usage} Master Seed").as_bytes(), master);
    let (mut key, mut chain): ([u8; 32], [u8; 32]) = (i[..32].try_into().unwrap(), i[32..].try_into().unwrap());
    for index in path {
        let mut data = vec![0u8];
        data.extend_from_slice(index.as_bytes());
        let i = hmac_sha512(&chain, &data);
        key = i[..32].try_into().unwrap();
        chain = i[32..].try_into().unwrap();
    }
    key
}

/// Attachment blob key (apiSession.ts:393-399).
pub fn blob_key(session_key: &EncryptionKey) -> [u8; 32] {
    match session_key.variant {
        Variant::DataKey => derive_key(&session_key.key, "Happy Blobs", &["session"]),
        Variant::Legacy => derive_key(&session_key.key, "Happy Blobs", &["master"]),
    }
}

pub fn hmac_sha512(key: &[u8], data: &[u8]) -> [u8; 64] {
    let mut m = <Hmac<Sha512> as Mac>::new_from_slice(key).expect("any key length");
    m.update(data);
    m.finalize().into_bytes().into()
}

pub fn random_array<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    rand::rngs::OsRng.fill_bytes(&mut b);
    b
}
