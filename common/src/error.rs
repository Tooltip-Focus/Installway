/// A patch was run against the wrong installed version. The install was not
/// modified.
#[derive(Debug)]
pub struct VersionMismatch {
    pub expected_from: String,
    pub found: String,
    pub to_version: String,
}

impl std::fmt::Display for VersionMismatch {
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

impl std::error::Error for VersionMismatch {}
