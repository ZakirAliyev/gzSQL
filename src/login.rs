//! Proves that a client knows a password without sending it, as in SCRAM
//! (RFC 5802 and 7677). What the server stores is not enough to log in, and
//! the client also finds out whether the server really knows the user.
//!
//! PostgreSQL's way to send this is in `connection`, our own in `native`.

use std::io;

use crate::error::{Error, Result};
use crate::sha256::{Hash, hmac, pbkdf2, sha256};

/// How slow it is to try a password. Costs a client about 20 ms.
const ITERATIONS: u32 = 50_000;

pub const SALT_LEN: usize = 16;

/// What is stored about a password.
#[derive(Debug, Clone, PartialEq)]
pub struct Verifier {
    pub salt: [u8; SALT_LEN],
    pub iterations: u32,
    pub stored_key: Hash,
    pub server_key: Hash,
}

impl Verifier {
    pub fn new(password: &str) -> Result<Verifier> {
        if password.is_empty() {
            return Err(Error::Query("the password cannot be empty".into()));
        }
        if password.chars().any(char::is_control) {
            return Err(Error::Query(
                "the password cannot have control characters".into(),
            ));
        }
        let salt = random()?;
        let salted = pbkdf2(password.as_bytes(), &salt, ITERATIONS);
        Ok(Verifier {
            salt,
            iterations: ITERATIONS,
            stored_key: sha256(&hmac(&salted, b"Client Key")),
            server_key: hmac(&salted, b"Server Key"),
        })
    }

    /// For a user who does not exist, so that a client cannot tell. It looks
    /// the same each time, and no password fits.
    pub fn fake(secret: &Hash, user: &str) -> Verifier {
        let made = hmac(secret, user.as_bytes());
        let mut salt = [0; SALT_LEN];
        salt.copy_from_slice(&made[..SALT_LEN]);
        Verifier {
            salt,
            iterations: ITERATIONS,
            stored_key: hmac(secret, &made),
            server_key: *secret,
        }
    }

    /// Checks the client's proof. `conversation` is all that both sides have
    /// said so far. Gives the server's own proof in return.
    pub fn check(&self, conversation: &[u8], proof: &[u8]) -> Option<Hash> {
        let proof: &Hash = proof.try_into().ok()?;
        let client_key = xor(proof, &hmac(&self.stored_key, conversation));
        // Always compares everything, so the time tells nothing.
        let wrong = sha256(&client_key)
            .iter()
            .zip(&self.stored_key)
            .fold(0, |wrong, (a, b)| wrong | (a ^ b));
        (wrong == 0).then(|| hmac(&self.server_key, conversation))
    }
}

/// The client's side: its proof, and what the server must answer.
pub fn prove(password: &str, salt: &[u8], iterations: u32, conversation: &[u8]) -> (Hash, Hash) {
    let salted = pbkdf2(password.as_bytes(), salt, iterations);
    let client_key = hmac(&salted, b"Client Key");
    let signature = hmac(&sha256(&client_key), conversation);
    let answer = hmac(&hmac(&salted, b"Server Key"), conversation);
    (xor(&client_key, &signature), answer)
}

fn xor(a: &Hash, b: &Hash) -> Hash {
    std::array::from_fn(|i| a[i] ^ b[i])
}

/// Bytes that nobody can guess.
pub fn random<const N: usize>() -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    fill_random(&mut bytes)?;
    Ok(bytes)
}

#[cfg(unix)]
fn fill_random(bytes: &mut [u8]) -> io::Result<()> {
    use std::io::Read;
    std::fs::File::open("/dev/urandom")?.read_exact(bytes)
}

/// The standard library has no random numbers, but it seeds the hash maps of
/// each new thread with those of the system.
#[cfg(not(unix))]
fn fill_random(bytes: &mut [u8]) -> io::Result<()> {
    use std::hash::{BuildHasher, RandomState};
    for part in bytes.chunks_mut(32) {
        let thread = std::thread::Builder::new().spawn(|| {
            let seed = RandomState::new();
            let numbers: [u64; 4] = std::array::from_fn(|i| seed.hash_one(i));
            sha256(&numbers.map(u64::to_le_bytes).concat())
        })?;
        let hash = thread.join().map_err(|_| io::Error::other("no random"))?;
        part.copy_from_slice(&hash[..part.len()]);
    }
    Ok(())
}

// ---- Base64, in which PostgreSQL sends keys ----

const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn to_base64(bytes: &[u8]) -> String {
    let mut text = String::new();
    for group in bytes.chunks(3) {
        let byte = |i: usize| u32::from(group.get(i).copied().unwrap_or(0));
        let bits = byte(0) << 16 | byte(1) << 8 | byte(2);
        for i in 0..4 {
            text.push(if i <= group.len() {
                char::from(DIGITS[(bits >> (18 - 6 * i)) as usize % 64])
            } else {
                '='
            });
        }
    }
    text
}

pub fn from_base64(text: &str) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    if !text.len().is_multiple_of(4) {
        return None;
    }
    let digits = text.trim_end_matches('=');
    if text.len() - digits.len() > 2 {
        return None;
    }
    for group in digits.as_bytes().chunks(4) {
        let mut bits = 0;
        for digit in group {
            bits = bits << 6 | DIGITS.iter().position(|d| d == digit)? as u32;
        }
        bits <<= 6 * (4 - group.len());
        bytes.extend(&bits.to_be_bytes()[1..group.len()]);
    }
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn follows_the_example_of_rfc_7677() {
        let salt = from_base64("W22ZaJ0SNY7soEsUEjb6gQ==").unwrap();
        let conversation = b"n=user,r=rOprNGfwEbeRWgbNEkqO,\
            r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,\
            s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096,\
            c=biws,r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0";
        let (proof, answer) = prove("pencil", &salt, 4096, conversation);
        assert_eq!(
            to_base64(&proof),
            "dHzbZapWIk4jUhN+Ute9ytag9zjfMHgsqmmiz7AndVQ="
        );
        assert_eq!(
            to_base64(&answer),
            "6rriTRBi23WpRR/wtup+mMhUZUn/dB5nLTJRsjl95G4="
        );
    }

    #[test]
    fn only_the_right_password_fits() {
        let verifier = Verifier::new("gizli söz").unwrap();
        let prove = |password: &str, conversation: &[u8]| {
            prove(password, &verifier.salt, verifier.iterations, conversation)
        };
        let (proof, answer) = prove("gizli söz", b"hello");
        assert_eq!(verifier.check(b"hello", &proof), Some(answer));
        assert_eq!(verifier.check(b"hallo", &proof), None);
        assert_eq!(verifier.check(b"hello", &proof[1..]), None);
        assert_eq!(
            verifier.check(b"hello", &prove("gizli soz", b"hello").0),
            None
        );
        // The same password looks different each time.
        assert_ne!(Verifier::new("gizli söz").unwrap(), verifier);
        let fake = Verifier::fake(&[7; 32], "nobody");
        assert_eq!(fake, Verifier::fake(&[7; 32], "nobody"));
        assert_ne!(fake.salt, Verifier::fake(&[7; 32], "noone").salt);
        for bad in ["", "a\nb"] {
            assert!(Verifier::new(bad).is_err());
        }
    }

    #[test]
    fn base64_goes_both_ways() {
        for (bytes, text) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(to_base64(bytes.as_bytes()), text);
            assert_eq!(from_base64(text).unwrap(), bytes.as_bytes());
        }
        for bad in ["Zg=", "Z===", "Zm9*", "Zg==Zg==", "ə"] {
            assert!(from_base64(bad).is_none(), "{bad}");
        }
    }
}
