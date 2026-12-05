//! The game build both endpoints must run.
//!
//! The title is a recompiled console image; a mod compiled against one build
//! can call a wrapper by RVA that another build does not have. The BLAKE3 the
//! loader already prints (`build Xbox Series master (b99f...)`) is the same
//! identity Palmhook checks, so the session compares it before any player is
//! admitted and refuses a mismatch with the two shortened hashes.

use std::fmt;

/// A 32-byte BLAKE3 identity of the original title executable.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BuildId([u8; 32]);

impl BuildId {
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Parse the 64 hexadecimal characters the loader prints.
    pub fn from_hex(text: &str) -> Result<Self, BuildIdError> {
        let text = text.trim();
        if text.len() != 64 {
            return Err(BuildIdError::Length(text.len()));
        }
        let mut bytes = [0u8; 32];
        for (index, pair) in text.as_bytes().chunks_exact(2).enumerate() {
            let high = hex_digit(pair[0]).ok_or(BuildIdError::Digit)?;
            let low = hex_digit(pair[1]).ok_or(BuildIdError::Digit)?;
            bytes[index] = high << 4 | low;
        }
        Ok(Self(bytes))
    }

    pub const fn bytes(self) -> [u8; 32] {
        self.0
    }

    pub fn short(self) -> String {
        use std::fmt::Write as _;
        let mut text = String::with_capacity(8);
        for byte in &self.0[..4] {
            let _ = write!(text, "{byte:02x}");
        }
        text
    }
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

impl fmt::Debug for BuildId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "BuildId({})", self.short())
    }
}

impl fmt::Display for BuildId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in self.0 {
            write!(formatter, "{byte:02x}")?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BuildIdError {
    Length(usize),
    Digit,
}

impl fmt::Display for BuildIdError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Length(length) => {
                write!(formatter, "a build hash has 64 hex characters, not {length}")
            }
            Self::Digit => formatter.write_str("a build hash contains a non-hex character"),
        }
    }
}

impl std::error::Error for BuildIdError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_loader_hash() {
        let id = BuildId::from_hex(
            "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93",
        )
        .unwrap();
        assert_eq!(id.bytes()[0], 0xb9);
        assert_eq!(id.short(), "b99f876b");
        assert_eq!(id.to_string().len(), 64);
    }

    #[test]
    fn refuses_wrong_lengths_and_characters() {
        assert_eq!(BuildId::from_hex("abc"), Err(BuildIdError::Length(3)));
        let mut text = "0".repeat(63);
        text.push('g');
        assert_eq!(BuildId::from_hex(&text), Err(BuildIdError::Digit));
    }
}
