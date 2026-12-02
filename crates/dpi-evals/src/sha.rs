// SHA-256 hex digest, `createHash("sha256").update(...).digest("hex")`.

use sha2::Digest;

/// `createHash("sha256").update(bytes).digest("hex")`.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = sha2::Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}
