//! Signed `g-0s.img` verification, one-shot `sbm_trial_once` rollback guard,
//! and warm-reset `CrashLogHeader` (`G-0SLOG1`) persistence for `g-0s` V1 MVP.

use alloc::string::String;
use alloc::vec::Vec;
use ed25519_dalek::{Signature, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::pathutil::normalize;
use crate::persist::atomic_write;
use crate::volume::{VolError, Volume};

/// Frozen 8-byte `g-0s.img` header magic (`G-0SIMG1`), matching `g-0s-abi`.
pub const G_0S_IMG_MAGIC: [u8; 8] = *b"G-0SIMG1";
/// Frozen `g-0s-abi` schema hash (RFC-0001 v0.4).
pub const G_0S_ABI_SCHEMA_HASH: u64 = 0xc947_5617_03da_694a;
/// Frozen 8-byte warm-reset crash log magic (`G-0SLOG1`), matching `g-0s-abi`.
pub const G_0S_CRASH_LOG_MAGIC: [u8; 8] = *b"G-0SLOG1";
/// Exact 32-byte `CrashLogHeader` size.
pub const G_0S_CRASH_HDR_BYTES: usize = 32;
/// Maximum allowed V1 `g-0s.img` size (2.5 MiB).
pub const G_0S_MAX_IMG_BYTES: usize = 2_621_440;

pub const G_0S_TRIAL_ONCE_PATH: &str = "\\EFI\\SBM\\sbm_trial_once.json";
pub const G_0S_LAST_CRASH_PATH: &str = "\\EFI\\SBM\\g-0s-last-crash.jsonl";
pub const G_0S_DEFAULT_IMG_PATH: &str = "\\EFI\\G-0S\\G-0S.IMG";
pub const G_0S_STUB_PATH_X64: &str = "\\EFI\\G-0S\\G-0S-STUB-X64.EFI";
pub const G_0S_STUB_PATH_AA64: &str = "\\EFI\\G-0S\\G-0S-STUB-AA64.EFI";
pub const G_0S_TRIAL_SCHEMA_V1: &str = "g-0s.trial.v1";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GoodOsError {
    TooShort,
    Oversized,
    BadMagic,
    AbiMismatch,
    BadBounds,
    DigestMismatch,
    BadSignature,
    PubkeyMismatch,
    BadJson,
    TrialClearFailed,
    Io,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrialOnceRequest {
    pub schema_version: String,
    pub img_path: String,
    pub stub_path: String,
    #[serde(default)]
    pub pinned_pubkey_hex: Option<String>,
    #[serde(default = "default_wdt")]
    pub watchdog_timeout_s: u32,
}

fn default_wdt() -> u32 {
    15
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedGoodOsImg {
    pub version: u32,
    pub arch: u32,
    pub component_count: u32,
    pub total_bytes: u64,
    pub boot_id: u64,
    pub payload_sha256: [u8; 32],
    pub pubkey: [u8; 32],
}

fn r32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}
fn r64(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes([
        b[o],
        b[o + 1],
        b[o + 2],
        b[o + 3],
        b[o + 4],
        b[o + 5],
        b[o + 6],
        b[o + 7],
    ])
}

/// Cryptographically verifies a signed `g-0s.img` bundle matching `g-0s-abi::ImgHeader`
/// and `g-0s-abi::ImgSignatureBlock` byte-for-byte (SHA-256 + Ed25519 + `ABI_SCHEMA_HASH`).
pub fn verify_g_0s_img(
    img: &[u8],
    pinned_pubkey: Option<&[u8; 32]>,
) -> Result<VerifiedGoodOsImg, GoodOsError> {
    if img.len() < 4096 {
        return Err(GoodOsError::TooShort);
    }
    if img.len() > G_0S_MAX_IMG_BYTES {
        return Err(GoodOsError::Oversized);
    }
    if img[0..8] != G_0S_IMG_MAGIC {
        return Err(GoodOsError::BadMagic);
    }
    let version = r32(img, 8);
    let arch = r32(img, 12);
    let total_bytes = r64(img, 16);
    let component_count = r32(img, 24);
    let abi_hash = r64(img, 32);
    let boot_id = r64(img, 40);
    let entries_offset = r32(img, 48) as usize;
    let sig_offset = r32(img, 52) as usize;

    if abi_hash != G_0S_ABI_SCHEMA_HASH {
        return Err(GoodOsError::AbiMismatch);
    }
    if component_count == 0
        || (total_bytes as usize) < 4096
        || (total_bytes as usize) > img.len()
        || entries_offset + 72 > 4096
        || sig_offset + 128 > 4096
    {
        return Err(GoodOsError::BadBounds);
    }

    // `ImgSignatureBlock`: ed25519_sig[64], ed25519_pubkey[32], payload_sha256[32]
    let mut ed25519_sig = [0u8; 64];
    ed25519_sig.copy_from_slice(&img[sig_offset..sig_offset + 64]);
    let mut pubkey = [0u8; 32];
    pubkey.copy_from_slice(&img[sig_offset + 64..sig_offset + 96]);
    let mut payload_sha256 = [0u8; 32];
    payload_sha256.copy_from_slice(&img[sig_offset + 96..sig_offset + 128]);

    if let Some(expected) = pinned_pubkey
        && &pubkey != expected
    {
        return Err(GoodOsError::PubkeyMismatch);
    }

    let computed = Sha256::digest(&img[4096..total_bytes as usize]);
    if computed.as_slice() != payload_sha256 {
        return Err(GoodOsError::DigestMismatch);
    }

    let mut signed_msg = [0u8; 96];
    signed_msg[0..64].copy_from_slice(&img[0..64]);
    signed_msg[64..96].copy_from_slice(&payload_sha256);
    let vk = VerifyingKey::from_bytes(&pubkey).map_err(|_| GoodOsError::BadSignature)?;
    let sig = Signature::from_bytes(&ed25519_sig);
    vk.verify_strict(&signed_msg, &sig)
        .map_err(|_| GoodOsError::BadSignature)?;

    Ok(VerifiedGoodOsImg {
        version,
        arch,
        component_count,
        total_bytes,
        boot_id,
        payload_sha256,
        pubkey,
    })
}

/// Atomically reads AND clears `\EFI\SBM\sbm_trial_once.json` BEFORE returning
/// `Some(req)`.
///
/// Safety invariant (RFC-0001 §2 / §10.2): if the flag cannot be cleared on
/// disk (for example, on a read-only or failing ESP), this function fails
/// closed with `Err(GoodOsError::TrialClearFailed)` so a hanging trial image can
/// NEVER trap the machine in a reboot loop.
pub fn consume_trial_once(vol: &dyn Volume) -> Result<Option<TrialOnceRequest>, GoodOsError> {
    let path = normalize(G_0S_TRIAL_ONCE_PATH);
    let bytes = match vol.read(&path) {
        Ok(b) => b,
        Err(VolError::NotFound) => return Ok(None),
        Err(VolError::Io) => return Err(GoodOsError::Io),
    };
    // CRITICAL: clear the one-shot flag BEFORE returning or jumping to g-0s.
    vol.remove(&path).map_err(|_| GoodOsError::TrialClearFailed)?;
    let req: TrialOnceRequest = serde_json::from_slice(&bytes).map_err(|_| GoodOsError::BadJson)?;
    if req.schema_version != G_0S_TRIAL_SCHEMA_V1 {
        return Err(GoodOsError::BadJson);
    }
    Ok(Some(req))
}

/// Decodes a 64-char hex Ed25519 public key (with optional `ed25519:` prefix).
pub fn parse_pubkey_hex(hex: &str) -> Option<[u8; 32]> {
    let s = hex.trim().strip_prefix("ed25519:").unwrap_or(hex.trim());
    if s.len() != 64 {
        return None;
    }
    let bytes = s.as_bytes();
    let mut out = [0u8; 32];
    for i in 0..32 {
        let hi = hex_nibble(bytes[i * 2])?;
        let lo = hex_nibble(bytes[i * 2 + 1])?;
        out[i] = (hi << 4) | lo;
    }
    Some(out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// CRC32C (Castagnoli) matching `g_0s_abi::crc32c`.
pub fn crc32c(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0x82F6_3B78 & mask);
        }
    }
    !crc
}

/// Validates a 32-byte `g-0s-abi::CrashLogHeader` (`G-0SLOG1` + header CRC32C
/// + payload CRC32C) and returns the JSONL payload slice if valid.
pub fn extract_valid_crash_log(buf: &[u8]) -> Option<&[u8]> {
    if buf.len() <= G_0S_CRASH_HDR_BYTES || buf[0..8] != G_0S_CRASH_LOG_MAGIC {
        return None;
    }
    let write_offset = r32(buf, 16) as usize;
    let payload_crc32 = r32(buf, 24);
    let header_crc32 = r32(buf, 28);
    if crc32c(&buf[0..28]) != header_crc32 {
        return None;
    }
    if write_offset == 0 || G_0S_CRASH_HDR_BYTES + write_offset > buf.len() {
        return None;
    }
    let payload = &buf[G_0S_CRASH_HDR_BYTES..G_0S_CRASH_HDR_BYTES + write_offset];
    if crc32c(payload) != payload_crc32 {
        return None;
    }
    Some(payload)
}

/// Persists a valid warm-reset `CrashLogHeader` buffer to `\EFI\SBM\g-0s-last-crash.jsonl`
/// and zeroes its magic header so it is not persisted twice.
pub fn persist_crash_log(vol: &dyn Volume, buf: &mut [u8]) -> Result<bool, GoodOsError> {
    let Some(payload) = extract_valid_crash_log(buf) else {
        return Ok(false);
    };
    let copy = Vec::from(payload);
    atomic_write(vol, G_0S_LAST_CRASH_PATH, &copy).map_err(|_| GoodOsError::Io)?;
    buf[0..8].fill(0);
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::volume::MemoryVolume;
    use ed25519_dalek::{Signer, SigningKey};

    fn make_signed_test_img() -> (Vec<u8>, [u8; 32]) {
        let seed = *b"g-0s-dev-ed25519-signing-seed-v1";
        let sk = SigningKey::from_bytes(&seed);
        let vk = sk.verifying_key().to_bytes();

        let payload = vec![0xAAu8; 4096];
        let total_bytes = (4096 + payload.len()) as u64;
        let mut img = vec![0u8; total_bytes as usize];
        img[0..8].copy_from_slice(&G_0S_IMG_MAGIC);
        img[8..12].copy_from_slice(&1u32.to_le_bytes()); // version
        img[12..16].copy_from_slice(&2u32.to_le_bytes()); // arch = x86_64
        img[16..24].copy_from_slice(&total_bytes.to_le_bytes());
        img[24..28].copy_from_slice(&1u32.to_le_bytes()); // component_count
        img[32..40].copy_from_slice(&G_0S_ABI_SCHEMA_HASH.to_le_bytes());
        img[40..48].copy_from_slice(&0x2027_0001u64.to_le_bytes());
        img[48..52].copy_from_slice(&192u32.to_le_bytes()); // entries_offset
        img[52..56].copy_from_slice(&64u32.to_le_bytes()); // sig_offset
        img[4096..].copy_from_slice(&payload);

        let digest = Sha256::digest(&payload);
        let mut signed_msg = [0u8; 96];
        signed_msg[0..64].copy_from_slice(&img[0..64]);
        signed_msg[64..96].copy_from_slice(digest.as_slice());
        let sig = sk.sign(&signed_msg).to_bytes();

        img[64..128].copy_from_slice(&sig);
        img[128..160].copy_from_slice(&vk);
        img[160..192].copy_from_slice(digest.as_slice());
        (img, vk)
    }

    #[test]
    fn signed_g_0s_img_verifies_and_tamper_fails_closed() {
        let (mut img, vk) = make_signed_test_img();
        let ok = verify_g_0s_img(&img, Some(&vk)).expect("valid image must verify");
        assert_eq!(ok.boot_id, 0x2027_0001);
        assert_eq!(ok.component_count, 1);

        // Tamper 1 byte of payload -> digest mismatch
        img[4096] ^= 0x01;
        assert_eq!(
            verify_g_0s_img(&img, Some(&vk)),
            Err(GoodOsError::DigestMismatch)
        );
    }

    #[test]
    fn trial_once_clears_before_jump_and_fails_closed_when_readonly() {
        let vol = MemoryVolume::new("esp", false, "ESP");
        let req = TrialOnceRequest {
            schema_version: String::from(G_0S_TRIAL_SCHEMA_V1),
            img_path: String::from(G_0S_DEFAULT_IMG_PATH),
            stub_path: String::from(G_0S_STUB_PATH_X64),
            pinned_pubkey_hex: None,
            watchdog_timeout_s: 15,
        };
        let encoded = serde_json::to_vec(&req).unwrap();
        vol.write(G_0S_TRIAL_ONCE_PATH, &encoded).unwrap();

        // First boot consumes & clears the flag BEFORE returning.
        let got = consume_trial_once(&vol).unwrap();
        assert_eq!(got, Some(req.clone()));
        assert!(!vol.exists(G_0S_TRIAL_ONCE_PATH));

        // Second boot (after watchdog reset) sees None -> automatic rollback to Linux sbm-core!
        assert_eq!(consume_trial_once(&vol).unwrap(), None);

        // If ESP is read-only and flag cannot be removed, fail closed so we never loop!
        vol.write(G_0S_TRIAL_ONCE_PATH, &encoded).unwrap();
        vol.set_read_only(true);
        assert_eq!(
            consume_trial_once(&vol),
            Err(GoodOsError::TrialClearFailed)
        );
    }

    #[test]
    fn crash_log_header_crc32c_persists_once_and_rejects_corruption() {
        let vol = MemoryVolume::new("esp", false, "ESP");
        let jsonl = b"{\"event\":\"fault\",\"task\":\"drv-nvme\"}\n";
        let mut buf = vec![0u8; 4096];
        buf[0..8].copy_from_slice(&G_0S_CRASH_LOG_MAGIC);
        buf[8..16].copy_from_slice(&0x2027_0001u64.to_le_bytes()); // boot_id
        buf[16..20].copy_from_slice(&(jsonl.len() as u32).to_le_bytes()); // write_offset
        buf[20..24].copy_from_slice(&1u32.to_le_bytes()); // flags
        buf[24..28].copy_from_slice(&crc32c(jsonl).to_le_bytes()); // payload_crc32
        let hdr_crc = crc32c(&buf[0..28]);
        buf[28..32].copy_from_slice(&hdr_crc.to_le_bytes()); // header_crc32
        buf[32..32 + jsonl.len()].copy_from_slice(jsonl);

        assert!(persist_crash_log(&vol, &mut buf).unwrap());
        assert_eq!(vol.read(G_0S_LAST_CRASH_PATH).unwrap(), jsonl);
        // Magic cleared -> second call is a no-op
        assert!(!persist_crash_log(&vol, &mut buf).unwrap());

        // Corrupted payload rejected
        buf[0..8].copy_from_slice(&G_0S_CRASH_LOG_MAGIC);
        buf[32] ^= 0xFF;
        assert!(!persist_crash_log(&vol, &mut buf).unwrap());
    }
}
