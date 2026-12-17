use std::process::ExitCode;

use crate::error::{LoadLibError, MissingAbiVersionError, VersionMismatchError};

/// Exit code used in Installway components. [0, 1, 2] are generic. [10->29] for installer. [30->59] for installer_builder. [60->89] for uninstaller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum IwExitCode {
    Success = 0,
    Failure = 1,
    Usage = 2,
    /// Exit code for a patch run against the wrong installed version. Distinct from
    /// generic failure (1) so a launcher can tell the two apart.
    VersionMismatch = 10,
    FailReadStdin = 11,
    FailJSONParse = 12,
    FailLoadLib = 13,
    MissingAbiVersion = 14, // Was exit 111
    AbiVersionMismatch = 15, // Was exit 112
    FailUseAbiFunction = 16 // Was 113 & 114
}

impl From<IwExitCode> for ExitCode {
    fn from(value: IwExitCode) -> Self {
        ExitCode::from(value as u8)
    }
}

impl IwExitCode {
    pub fn from_error(e: &anyhow::Error) -> Self {
        if Self::has::<VersionMismatchError>(e) {
            return Self::VersionMismatch;
        }
        if Self::has::<LoadLibError>(e) {
            return Self::FailLoadLib;
        }
        if Self::has::<MissingAbiVersionError>(e) {
            return Self::MissingAbiVersion;
        }
        if Self::has::<MissingAbiVersionError>(e) {
            return Self::AbiVersionMismatch;
        }
        Self::Failure
    }

    fn has<T: std::error::Error + Send + Sync + 'static>(e: &anyhow::Error) -> bool {
        e.downcast_ref::<T>().is_some()
    }
}

#[cfg(test)]
mod tests {
    use crate::exitcode::IwExitCode;

    #[test]
    fn check_iw_exit_codes() {
        assert_eq!(IwExitCode::Success as u8, 0);
        assert_eq!(IwExitCode::Failure as u8, 1);
        assert_eq!(IwExitCode::Usage as u8, 2);
        assert_eq!(IwExitCode::VersionMismatch as u8, 10);
        assert_eq!(IwExitCode::FailReadStdin as u8, 11);
        assert_eq!(IwExitCode::FailJSONParse as u8, 12);
        assert_eq!(IwExitCode::FailLoadLib as u8, 13);
        assert_eq!(IwExitCode::MissingAbiVersion as u8, 14);
        assert_eq!(IwExitCode::AbiVersionMismatch as u8, 15);
        assert_eq!(IwExitCode::FailUseAbiFunction as u8, 16);
    }
}
