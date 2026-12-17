use std::process::ExitCode;

use crate::error::VersionMismatch;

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
}

impl From<IwExitCode> for ExitCode {
    fn from(value: IwExitCode) -> Self {
        ExitCode::from(value as u8)
    }
}

impl IwExitCode {
    pub fn from_error(e: &anyhow::Error) -> Self {
        if Self::has::<VersionMismatch>(e) {
            return Self::VersionMismatch;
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
    }
}
