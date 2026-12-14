//! SHA-256 (FIPS 180-4), and what is built from it for passwords: HMAC
//! (RFC 2104) and PBKDF2 (RFC 8018).

pub type Hash = [u8; 32];

const BLOCK: usize = 64;

const START: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];

const ROUNDS: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/// A hash of which some whole blocks are done.
#[derive(Clone, Copy)]
struct State {
    words: [u32; 8],
    /// Bytes so far.
    len: u64,
}

impl State {
    fn new() -> State {
        State {
            words: START,
            len: 0,
        }
    }

    fn add(&mut self, block: &[u8; BLOCK]) {
        let mut w = [0_u32; 64];
        for (word, bytes) in w.iter_mut().zip(block.as_chunks().0) {
            *word = u32::from_be_bytes(*bytes);
        }
        for i in 16..64 {
            let (a, b) = (w[i - 15], w[i - 2]);
            let a = a.rotate_right(7) ^ a.rotate_right(18) ^ (a >> 3);
            let b = b.rotate_right(17) ^ b.rotate_right(19) ^ (b >> 10);
            w[i] = w[i - 16]
                .wrapping_add(a)
                .wrapping_add(w[i - 7])
                .wrapping_add(b);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.words;
        for (word, round) in w.iter().zip(&ROUNDS) {
            let sum = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let choice = (e & f) ^ (!e & g);
            let first = h
                .wrapping_add(sum)
                .wrapping_add(choice)
                .wrapping_add(*round)
                .wrapping_add(*word);
            let sum = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let majority = (a & b) ^ (a & c) ^ (b & c);
            let second = sum.wrapping_add(majority);
            (h, g, f, e) = (g, f, e, d.wrapping_add(first));
            (d, c, b, a) = (c, b, a, first.wrapping_add(second));
        }
        for (word, new) in self.words.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *word = word.wrapping_add(new);
        }
        self.len += BLOCK as u64;
    }

    /// Adds the last bytes and gives the result.
    fn finish(mut self, parts: &[&[u8]]) -> Hash {
        let mut block = [0; BLOCK];
        let mut used = 0;
        let mut len = self.len;
        for byte in parts.iter().copied().flatten() {
            block[used] = *byte;
            used += 1;
            len += 1;
            if used == BLOCK {
                self.add(&block);
                (block, used) = ([0; BLOCK], 0);
            }
        }
        // The end is marked by a one bit, zeros, and the length in bits.
        block[used] = 0x80;
        if used >= BLOCK - 8 {
            self.add(&block);
            block = [0; BLOCK];
        }
        block[BLOCK - 8..].copy_from_slice(&(len * 8).to_be_bytes());
        self.add(&block);

        let mut hash = [0; 32];
        for (bytes, word) in hash.as_chunks_mut().0.iter_mut().zip(self.words) {
            *bytes = word.to_be_bytes();
        }
        hash
    }
}

pub fn sha256(bytes: &[u8]) -> Hash {
    State::new().finish(&[bytes])
}

/// A key for HMAC, with the part of the work that is the same for every text.
struct Key {
    inner: State,
    outer: State,
}

impl Key {
    fn new(key: &[u8]) -> Key {
        let mut block = [0; BLOCK];
        if key.len() > BLOCK {
            block[..32].copy_from_slice(&sha256(key));
        } else {
            block[..key.len()].copy_from_slice(key);
        }
        let start = |pad: u8| {
            let mut state = State::new();
            state.add(&block.map(|b| b ^ pad));
            state
        };
        Key {
            inner: start(0x36),
            outer: start(0x5c),
        }
    }

    fn sign(&self, parts: &[&[u8]]) -> Hash {
        self.outer.finish(&[&self.inner.finish(parts)])
    }
}

/// HMAC-SHA-256.
pub fn hmac(key: &[u8], text: &[u8]) -> Hash {
    Key::new(key).sign(&[text])
}

/// PBKDF2 with HMAC-SHA-256, for a result of one hash. It is slow on purpose:
/// whoever steals the result must spend the same time on every guess.
pub fn pbkdf2(password: &[u8], salt: &[u8], iterations: u32) -> Hash {
    let key = Key::new(password);
    let mut last = key.sign(&[salt, &1_u32.to_be_bytes()]);
    let mut sum = last;
    for _ in 1..iterations {
        last = key.sign(&[&last]);
        for (sum, byte) in sum.iter_mut().zip(last) {
            *sum ^= byte;
        }
    }
    sum
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn agrees_with_published_examples() {
        for (text, wanted) in [
            (
                "",
                "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            ),
            (
                "abc",
                "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            ),
            (
                "abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq",
                "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1",
            ),
            (
                &"a".repeat(1_000_000),
                "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0",
            ),
        ] {
            assert_eq!(hex(&sha256(text.as_bytes())), wanted);
        }
        // RFC 4231, cases 2 and 6.
        assert_eq!(
            hex(&hmac(b"Jefe", b"what do ya want for nothing?")),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        let text = b"Test Using Larger Than Block-Size Key - Hash Key First";
        assert_eq!(
            hex(&hmac(&[0xaa; 131], text)),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
        // RFC 7914, section 11 (the first half).
        assert_eq!(
            hex(&pbkdf2(b"passwd", b"salt", 1)),
            "55ac046e56e3089fec1691c22544b605f94185216dde0465e68b9d57c20dacbc"
        );
        assert_eq!(
            hex(&pbkdf2(b"Password", b"NaCl", 80_000)),
            "4ddcd8f60b98be21830cee5ef22701f9641a4418d04c0414aeff08876b34ab56"
        );
    }

    #[test]
    fn every_length_around_a_block_works() {
        // Hashing in one go and with a finished first block must agree.
        for len in 0..200 {
            let bytes: Vec<u8> = (0..len).map(|i| i as u8).collect();
            let (a, b) = bytes.split_at(len / 3);
            assert_eq!(State::new().finish(&[a, b]), sha256(&bytes));
        }
        assert_ne!(sha256(&[0; 55]), sha256(&[0; 56]));
    }
}
