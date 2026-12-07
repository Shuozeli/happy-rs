//! cuid2 ids, same algorithm as `@paralleldrive/cuid2` (`createId`, `isCuid`).
//! Output: 24 chars `[a-z][0-9a-z]{23}`.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use rand::Rng;
use sha3::{Digest, Sha3_512};

pub const DEFAULT_LENGTH: usize = 24;
pub const BIG_LENGTH: usize = 32;
const INITIAL_COUNT_MAX: u64 = 476_782_367;

fn entropy(len: usize) -> String {
    let mut rng = rand::thread_rng();
    (0..len).map(|_| char::from_digit(rng.gen_range(0..36), 36).unwrap()).collect()
}

/// Big-endian bytes -> base36 (BigInt.toString(36)).
fn to_base36(bytes: &[u8]) -> String {
    let mut num: Vec<u8> = bytes.iter().copied().skip_while(|b| *b == 0).collect();
    if num.is_empty() {
        return "0".into();
    }
    let mut out = Vec::new();
    while !num.is_empty() {
        let mut rem = 0u32;
        let mut next = Vec::with_capacity(num.len());
        for &b in &num {
            let cur = rem * 256 + b as u32;
            let q = cur / 36;
            rem = cur % 36;
            if !(next.is_empty() && q == 0) {
                next.push(q as u8);
            }
        }
        out.push(char::from_digit(rem, 36).unwrap());
        num = next;
    }
    out.iter().rev().collect()
}

/// cuid2 `hash`: base36(sha3-512(input)) without its first character.
pub fn hash(input: &str) -> String {
    to_base36(&Sha3_512::digest(input.as_bytes()))[1..].to_owned()
}

fn fingerprint() -> &'static str {
    static FP: OnceLock<String> = OnceLock::new();
    FP.get_or_init(|| hash(&entropy(BIG_LENGTH))[..BIG_LENGTH].to_owned())
}

fn counter() -> u64 {
    static C: OnceLock<AtomicU64> = OnceLock::new();
    C.get_or_init(|| AtomicU64::new(rand::thread_rng().gen_range(0..INITIAL_COUNT_MAX))).fetch_add(1, Ordering::Relaxed)
}

fn base36_u64(mut n: u64) -> String {
    if n == 0 {
        return "0".into();
    }
    let mut s = Vec::new();
    while n > 0 {
        s.push(char::from_digit((n % 36) as u32, 36).unwrap());
        n /= 36;
    }
    s.iter().rev().collect()
}

/// `createId()`.
pub fn create_id() -> String {
    let first = (b'a' + rand::thread_rng().gen_range(0..26u8)) as char;
    let time = base36_u64(SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64);
    let input = format!("{time}{}{}{}", entropy(DEFAULT_LENGTH), base36_u64(counter()), fingerprint());
    format!("{first}{}", &hash(&input)[1..DEFAULT_LENGTH])
}

/// `isCuid(id)`: 2..=32 chars of `[0-9a-z]`.
pub fn is_cuid(id: &str) -> bool {
    (2..=BIG_LENGTH).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_digit() || b.is_ascii_lowercase())
}
