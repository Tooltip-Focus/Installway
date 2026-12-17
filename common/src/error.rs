/// A patch was run against the wrong installed version. The install was not
/// modified.
#[derive(Debug)]
pub struct VersionMismatchError {
    pub expected_from: String,
    pub found: String,
    pub to_version: String,
}

impl std::fmt::Display for VersionMismatchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let found = if self.found.is_empty() {
            "no version".to_string()
        } else {
            format!("version {}", self.found)
        };
        write!(
            f,
            "This update applies to version {}, but {} is installed. \
             Run the full {} installer instead.",
            self.expected_from, found, self.to_version
        )
    }
}

impl std::error::Error for VersionMismatchError {}

#[derive(Debug)]
pub struct LoadLibError;

impl std::fmt::Display for LoadLibError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "LoadLibrary failed")
    }
}

impl std::error::Error for LoadLibError {}

#[derive(Debug)]
pub struct MissingAbiVersionError;

impl std::fmt::Display for MissingAbiVersionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Plugin missing installway_abi_version")
    }
}

impl std::error::Error for MissingAbiVersionError {}

#[derive(Debug)]
pub struct AbiVersionMismatchError;

impl std::fmt::Display for AbiVersionMismatchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Plugin missing installway_abi_version")
    }
}

impl std::error::Error for AbiVersionMismatchError {}

#[derive(Debug)]
pub struct AbiUseError {
    pub func: String
}

impl std::fmt::Display for AbiUseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Plugin missing abi function {}", &self.func)
    }
}

impl std::error::Error for AbiUseError {}