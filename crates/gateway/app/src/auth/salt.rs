//! The handoff salt: what the `/auth` cookie's session proof is derived
//! from, alongside the live key.

use std::fmt::{self, Write as _};
use std::io::{BufRead, Write};

/// The salt the `/auth` handoff derives its cookie's session proof from.
///
/// A gateway that runs alone generates one when it starts, so its cookies
/// stop verifying when it exits. A supervisor generates one for its lifetime
/// and hands it to every child it launches, as the first line of the child's
/// stdin, so a supervised restart keeps the Settings page signed in. A
/// changed key still signs it out, because the proof covers the key too.
#[derive(Clone, Copy)]
pub struct HandoffSalt([u8; 32]);

impl HandoffSalt {
    /// A fresh salt from the OS-seeded CSPRNG, as for the generated bearer
    /// key: the salt keeps a harvested handoff cookie from ever resolving to
    /// the long-term key.
    #[must_use]
    pub fn generate() -> Self {
        use rand::Rng as _;

        let mut salt = [0u8; 32];
        rand::rng().fill(&mut salt);

        Self(salt)
    }

    /// Writes the salt as one line of hex, the form a supervised child reads
    /// from its stdin.
    ///
    /// # Errors
    /// Returns the I/O error of the write.
    pub fn write_line(&self, output: &mut impl Write) -> std::io::Result<()> {
        let mut line = String::with_capacity(65);

        for byte in self.0 {
            let _ = write!(line, "{byte:02x}");
        }
        line.push('\n');

        output.write_all(line.as_bytes())?;
        output.flush()
    }

    /// Reads the line [`Self::write_line`] wrote, and nothing after it.
    /// `None` when the input ends first or the line is not 64 hex digits.
    pub fn read_line(input: &mut impl BufRead) -> Option<Self> {
        let mut line = String::new();
        input.read_line(&mut line).ok()?;

        let hex = line.trim_end();

        if hex.len() != 64 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }

        let mut salt = [0u8; 32];

        for (byte, pair) in salt.iter_mut().zip(hex.as_bytes().chunks(2)) {
            *byte = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
        }

        Some(Self(salt))
    }

    /// The salt's bytes, for the session proof.
    pub(crate) fn bytes(self) -> [u8; 32] {
        self.0
    }
}

// The salt is half of every cookie's proof, so it never reaches a log.
impl fmt::Debug for HandoffSalt {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("HandoffSalt(..)")
    }
}

#[cfg(test)]
#[path = "salt-tests.rs"]
mod tests;
