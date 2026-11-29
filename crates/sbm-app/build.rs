//! Computes Smart Boot Menu's compile-time software version and source identity
//! following the `g-ai/versioning` (0SFS / FOSS Earth) standard:
//!
//! - `SBM_VERSION`: `YY.MM.DD#N` (HEAD committer UTC date and 1-based commit
//!   count on that UTC date across the latest 400 commits), or `YY.MM.DD LTS`
//!   if HEAD is tagged `YY.MM.DD-LTS`. Override with `SBM_VERSION` env var.
//! - `SBM_SOURCE_VERSION`: 12-character short Git commit hash with `-dirty`
//!   suffix when the working tree has uncommitted changes.

use std::env;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

const VERSION_LOOKBACK: &str = "400";

fn main() {
    println!("cargo:rerun-if-env-changed=SBM_VERSION");

    let manifest_dir = env::var("CARGO_MANIFEST_DIR").unwrap_or_else(|_| ".".into());
    let dir = Path::new(&manifest_dir);
    emit_git_rerun_hints(dir);

    let version = env::var("SBM_VERSION")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| git_lts_tag(dir))
        .or_else(|| git_commit_version(dir))
        .unwrap_or_else(|| env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.1.0".into()));

    let source_version = git_source_version(dir).unwrap_or_else(|| "unknown".into());

    println!("cargo:rustc-env=SBM_VERSION={version}");
    println!("cargo:rustc-env=SBM_SOURCE_VERSION={source_version}");
    emit_component_metadata(dir);
}

fn emit_component_metadata(dir: &Path) {
    fn setting<T: core::str::FromStr>(name: &str, default: T) -> T {
        println!("cargo:rerun-if-env-changed={name}");
        match env::var(name) {
            Ok(value) => value.parse().unwrap_or_else(|_| panic!("invalid {name}")),
            Err(env::VarError::NotPresent) => default,
            Err(err) => panic!("invalid {name}: {err}"),
        }
    }

    for name in [
        "UEFI_BASE_ABI",
        "UEFI_BASE_EPOCH_UEFI_BOOT",
        "UEFI_BASE_EPOCH_UEFI_UI",
        "UEFI_BASE_EPOCH_UEFI_BUNDLE",
        "UEFI_BASE_EPOCH_UEFI_LOGO",
    ] {
        let value = setting(name, 1u32);
        println!("cargo:rustc-env={name}={value}");
    }
    let git_unix = git_output(dir, &["log", "-1", "--format=%ct"])
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(0);
    let source_unix = setting("SOURCE_DATE_EPOCH", git_unix);
    let build_unix = setting("UEFI_BUILD_UNIX", source_unix);
    assert!(build_unix >= 0, "invalid UEFI_BUILD_UNIX");
    println!("cargo:rustc-env=UEFI_BUILD_UNIX={build_unix}");

    let production = setting("SBM_PRODUCTION_TRUST", 1u8);
    assert!(production <= 1, "SBM_PRODUCTION_TRUST must be 0 or 1");
    println!("cargo:rustc-env=SBM_PRODUCTION_TRUST={production}");

    println!("cargo:rerun-if-env-changed=SBM_RELEASE_KEYS");
    let keys = match env::var_os("SBM_RELEASE_KEYS").filter(|value| !value.is_empty()) {
        Some(path) => {
            let path = dir.join("../..").join(path);
            println!("cargo:rerun-if-changed={}", path.display());
            let file = std::fs::File::open(path).expect("open SBM_RELEASE_KEYS");
            let mut bytes = Vec::new();
            file.take(16 * 1024 + 1)
                .read_to_end(&mut bytes)
                .expect("read SBM_RELEASE_KEYS");
            sbm_verify::parse_trust_keys(&bytes, sbm_types::KeyScope::Release)
                .expect("SBM_RELEASE_KEYS must contain a valid release public key set");
            bytes
        }
        None => br#"{"schema_version":"1.0","scope":"release","keys":[]}"#.to_vec(),
    };
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
    std::fs::write(out.join("component-release-keys.json"), keys).expect("write release keys");
}

fn git_output(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8(out.stdout).ok()?;
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn emit_git_rerun_hints(dir: &Path) {
    let Some(git_dir_raw) = git_output(dir, &["rev-parse", "--git-dir"]) else {
        return;
    };
    let git_dir = PathBuf::from(&git_dir_raw);
    let git_dir = if git_dir.is_absolute() {
        git_dir
    } else {
        dir.join(git_dir)
    };
    let head = git_dir.join("HEAD");
    if head.exists() {
        println!("cargo:rerun-if-changed={}", head.display());
        if let Ok(head_text) = std::fs::read_to_string(&head)
            && let Some(ref_rel) = head_text.trim().strip_prefix("ref: ")
        {
            let ref_path = git_dir.join(ref_rel.trim());
            if ref_path.exists() {
                println!("cargo:rerun-if-changed={}", ref_path.display());
            }
        }
    }
    let packed = git_dir.join("packed-refs");
    if packed.exists() {
        println!("cargo:rerun-if-changed={}", packed.display());
    }
}

fn git_source_version(dir: &Path) -> Option<String> {
    let short = git_output(dir, &["rev-parse", "--short=12", "HEAD"])?;
    let dirty = git_output(dir, &["status", "--short"]).is_some();
    Some(if dirty {
        format!("{short}-dirty")
    } else {
        short
    })
}

fn git_lts_tag(dir: &Path) -> Option<String> {
    let tags = git_output(dir, &["tag", "--points-at", "HEAD"])?;
    for tag in tags.lines().map(str::trim) {
        if is_lts_tag(tag) {
            return Some(format!("{} LTS", &tag[..8]));
        }
    }
    None
}

fn is_lts_tag(tag: &str) -> bool {
    let b = tag.as_bytes();
    b.len() == 12
        && b[0].is_ascii_digit()
        && b[1].is_ascii_digit()
        && b[2] == b'.'
        && b[3].is_ascii_digit()
        && b[4].is_ascii_digit()
        && b[5] == b'.'
        && b[6].is_ascii_digit()
        && b[7].is_ascii_digit()
        && &b[8..] == b"-LTS"
}

fn git_commit_version(dir: &Path) -> Option<String> {
    let raw = git_output(
        dir,
        &["log", &format!("-n{VERSION_LOOKBACK}"), "--format=%ct"],
    )?;
    let mut days = Vec::new();
    for line in raw.lines() {
        if let Ok(secs) = line.trim().parse::<i64>() {
            days.push(utc_ymd_from_unix(secs));
        }
    }
    let head = *days.first()?;
    let count = days.iter().filter(|&&d| d == head).count();
    let (year, month, day) = head;
    Some(format!(
        "{:02}.{:02}.{:02}#{count}",
        year.rem_euclid(100),
        month,
        day
    ))
}

fn utc_ymd_from_unix(unix_secs: i64) -> (i64, u32, u32) {
    let days = unix_secs.div_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m as u32, d as u32)
}
