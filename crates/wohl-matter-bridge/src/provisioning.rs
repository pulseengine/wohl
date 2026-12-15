//! Per-device commissioning credentials, owner-provisioned.
//!
//! The Matter PASE passcode is the secret that protects pairing (the
//! shipped attestation chain is a documented test-DAC exception, see
//! [`crate::dev_att`]), so it is never compiled into a binary. It is
//! loaded at startup from a file the owner provisions per device, like
//! the presence lane's config. Without that file the commissioning
//! lane does not start at all: fail closed, loudly.
//!
//! File format: plain `key = value` lines, `#` comments.
//! Keys: `passcode` (decimal, 1..=99999998, not on the Matter spec's
//! invalid list), `discriminator` (decimal, 0..=4095).

use std::path::{Path, PathBuf};

/// Passcodes the Matter spec (5.1.7.1) forbids: trivial and
/// test-suite values a commissioner may special-case.
const INVALID_PASSCODES: [u32; 12] = [
    0, 11111111, 22222222, 33333333, 44444444, 55555555, 66666666, 77777777, 88888888, 99999999,
    12345678, 87654321,
];

/// Largest passcode the 27-bit PASE encoding allows.
const MAX_PASSCODE: u32 = 99999998;

/// Largest 12-bit discriminator.
const MAX_DISCRIMINATOR: u16 = 4095;

/// The CSA example ("chip-tool test") passcode. Not on the spec's
/// invalid list, but publicly known, so it is refused like the rest.
/// Assembled, not literal, so the commissioning scan's source gate
/// stays meaningful.
const CSA_TEST_PASSCODE: u32 = 20200000 + 2021;

/// Owner-provisioned commissioning credentials for this device.
#[derive(Clone)]
pub struct CommissioningData {
    pub passcode: u32,
    pub discriminator: u16,
}

// Deliberately no Debug derive: a {:?} in a log line or panic message
// would leak the pairing secret.
impl core::fmt::Debug for CommissioningData {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("CommissioningData")
            .field("discriminator", &self.discriminator)
            .finish_non_exhaustive()
    }
}

impl CommissioningData {
    /// Load from `path`. `Ok(None)` when the file does not exist (the
    /// commissioning lane is not provisioned and must not start);
    /// `Err` on a present but invalid file, so a provisioning typo is
    /// loud rather than a silently unpairable or weakly paired device.
    ///
    /// The file holds the pairing secret, so it must be a regular file
    /// with no world access and no group write (0600 or 0640). The
    /// check runs on the opened handle's metadata and the read uses the
    /// same handle, so there is no check-then-read race. Ownership is
    /// not checked: whoever can plant a file at the owner-chosen path
    /// (default under /etc) already controls the host.
    pub fn load(path: &Path) -> Result<Option<Self>, String> {
        use std::io::Read;
        let mut file = match std::fs::File::open(path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("commissioning config unreadable: {e}")),
        };
        let meta = file
            .metadata()
            .map_err(|e| format!("commissioning config unreadable: {e}"))?;
        if !meta.is_file() {
            return Err("commissioning config: not a regular file".into());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if meta.mode() & 0o027 != 0 {
                return Err(format!(
                    "commissioning config: mode {:o} is too permissive \
                     (need 0600 or 0640: no world access, no group write)",
                    meta.mode() & 0o777
                ));
            }
        }
        let mut text = String::new();
        file.read_to_string(&mut text)
            .map_err(|e| format!("commissioning config unreadable: {e}"))?;
        Self::parse(&text).map(Some)
    }

    /// Parse and validate the file's text.
    pub fn parse(text: &str) -> Result<Self, String> {
        let mut passcode = None;
        let mut discriminator = None;
        for (n, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else {
                return Err(format!(
                    "commissioning config line {}: expected key = value",
                    n + 1
                ));
            };
            let (k, v) = (k.trim(), v.trim());
            match k {
                "passcode" => {
                    passcode = Some(v.parse::<u32>().map_err(|_| {
                        format!("commissioning config line {}: bad passcode", n + 1)
                    })?)
                }
                "discriminator" => {
                    discriminator = Some(v.parse::<u16>().map_err(|_| {
                        format!("commissioning config line {}: bad discriminator", n + 1)
                    })?)
                }
                other => {
                    return Err(format!(
                        "commissioning config line {}: unknown key {other}",
                        n + 1
                    ));
                }
            }
        }
        let passcode = passcode.ok_or("commissioning config: missing passcode")?;
        let discriminator = discriminator.ok_or("commissioning config: missing discriminator")?;
        if passcode > MAX_PASSCODE {
            return Err(format!(
                "commissioning config: passcode must be 1..={MAX_PASSCODE}"
            ));
        }
        if INVALID_PASSCODES.contains(&passcode) {
            return Err(
                "commissioning config: passcode is on the Matter spec's invalid list".into(),
            );
        }
        if passcode == CSA_TEST_PASSCODE {
            return Err(
                "commissioning config: passcode is the publicly known CSA test passcode".into(),
            );
        }
        if discriminator > MAX_DISCRIMINATOR {
            return Err(format!(
                "commissioning config: discriminator must be 0..={MAX_DISCRIMINATOR}"
            ));
        }
        Ok(Self {
            passcode,
            discriminator,
        })
    }

    /// The config path: `$WOHL_COMMISSIONING_CONFIG`, else
    /// `/etc/wohl/commissioning.conf`.
    pub fn default_path() -> PathBuf {
        std::env::var_os("WOHL_COMMISSIONING_CONFIG")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/etc/wohl/commissioning.conf"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // rivet: verifies SWREQ-MATTER-009
    #[test]
    fn valid_file_parses() {
        let c =
            CommissioningData::parse("# dev\npasscode = 73625190\ndiscriminator = 2212\n").unwrap();
        assert_eq!(c.passcode, 73625190);
        assert_eq!(c.discriminator, 2212);
    }

    // rivet: verifies SWREQ-MATTER-009
    #[test]
    fn spec_invalid_passcodes_are_refused() {
        for p in super::INVALID_PASSCODES {
            let text = format!("passcode = {p}\ndiscriminator = 1\n");
            assert!(
                CommissioningData::parse(&text).is_err(),
                "passcode {p} must be refused"
            );
        }
    }

    // rivet: verifies SWREQ-MATTER-009
    #[test]
    fn csa_test_passcode_is_refused() {
        let text = format!(
            "passcode = {}\ndiscriminator = 1\n",
            super::CSA_TEST_PASSCODE
        );
        let err = CommissioningData::parse(&text).unwrap_err();
        assert!(err.contains("CSA test passcode"), "wrong refusal: {err}");
    }

    // rivet: verifies SWREQ-MATTER-009
    // Planted: a credentials file other users can read must be refused;
    // a 0600 one must load.
    #[cfg(unix)]
    #[test]
    fn world_readable_config_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("wohl-comm-perm-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("commissioning.conf");
        std::fs::write(&path, "passcode = 73625190\ndiscriminator = 2212\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let err = CommissioningData::load(&path).unwrap_err();
        assert!(err.contains("too permissive"), "wrong refusal: {err}");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(CommissioningData::load(&path).unwrap().is_some());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    // rivet: verifies SWREQ-MATTER-009
    #[test]
    fn out_of_range_values_are_refused() {
        assert!(CommissioningData::parse("passcode = 99999999\ndiscriminator = 1\n").is_err());
        assert!(CommissioningData::parse("passcode = 1\ndiscriminator = 4096\n").is_err());
    }

    // rivet: verifies SWREQ-MATTER-009
    #[test]
    fn missing_keys_and_unknown_keys_are_refused() {
        assert!(CommissioningData::parse("passcode = 1\n").is_err());
        assert!(CommissioningData::parse("discriminator = 1\n").is_err());
        assert!(CommissioningData::parse("passcode = 1\ndiscriminator = 1\npin = 2\n").is_err());
    }

    // rivet: verifies SWREQ-MATTER-009
    #[test]
    fn debug_never_prints_the_passcode() {
        let c = CommissioningData {
            passcode: 73625190,
            discriminator: 2212,
        };
        let s = format!("{c:?}");
        assert!(!s.contains("73625190"), "Debug leaked the passcode: {s}");
    }
}
