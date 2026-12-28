use crate::model::file_assoc::FileAssoc;
use crate::model::install_dir_restriction::InstallDirRestriction;
use crate::model::launch_option::LaunchOption;
use crate::model::manifest::Manifest;
use crate::model::payload_kind::PayloadKind;
use crate::model::plugin_entry::PluginEntry;
use crate::model::registry_entry::RegistryEntry;
use crate::model::shortcut_entry::ShortcutEntry;
use crate::model::uninstall_dir_policy::UninstallDirPolicy;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct InstallerPayload {
    pub kind: PayloadKind,
    /// Human-facing display name: ARP `DisplayName`, version-info ProductName,
    /// installer/uninstaller UI text, and the shortcut label.
    pub product: String,
    #[serde(default)]
    pub product_id: String,
    /// Used for the per-user uninstall data folder
    /// and the Add/Remove Programs "Publisher" field.
    #[serde(default)]
    pub publisher: String,
    /// Hintway tenant UUID.
    /// Ignored by binaries built without the `hintway` feature.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hintway_tenant_id: Option<String>,
    pub from_version: Option<String>,
    pub to_version: String,
    pub min_installer_version: String,
    pub payload_blake3: String,
    pub manifest: Manifest,
    /// Optional EULA source shown as CommonMark on the License page.
    /// `None` falls back to a built-in placeholder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license_text: Option<String>,
    /// Per-language CommonMark EULA translations, keyed by 2-letter UI
    /// language code (`"fr"`). See [`license_for`](Self::license_for).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub license_texts: BTreeMap<String, String>,
    /// File-type associations to register under `HKCU\Software\Classes`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub associations: Vec<FileAssoc>,
    /// Shortcuts (`.lnk`) to create at install.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shortcuts: Vec<ShortcutEntry>,
    /// Ignore the installed version and reinstall from scratch
    /// (rewrite all files, remove orphans).
    #[serde(default)]
    pub force_reinstall: bool,
    /// Remove existing files not in this build's manifest (unknown / leftover
    /// files) during a Full install. Opt-in so an upgrade or
    /// reinstall leaves a clean directory. Unlike [`force_reinstall`], known files
    /// are still hash-skipped (not rewritten).
    #[serde(default)]
    pub purge_unknown_files: bool,
    /// Hide the License page in the interactive UI.
    #[serde(default)]
    pub skip_license: bool,
    /// Hide the Choose-location page; install straight to the default path.
    #[serde(default)]
    pub skip_path: bool,
    /// Let the runtime `--force-show-path-window` flag bring back the
    /// Choose-location page hidden by [`skip_path`](Self::skip_path).
    #[serde(default)]
    pub allow_force_path_window_state: bool,
    /// Whether a fresh interactive install may target a non-empty folder.
    /// Defaults to [`InstallDirRestriction::Enforce`]; see that type's docs.
    #[serde(default)]
    pub install_dir_restriction: InstallDirRestriction,
    /// What the uninstaller removes from the install directory. Defaults to
    /// [`UninstallDirPolicy::Purge`]; see that type's docs.
    #[serde(default)]
    pub uninstall_dir_policy: UninstallDirPolicy,
    /// Default install directory the UI proposes.
    /// May contain `%VAR%` env tokens (e.g. `%LOCALAPPDATA%\Programs\MyApp`).
    /// `None` falls back to `%LOCALAPPDATA%\Programs\<product>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_install_dir: Option<String>,
    /// When set, an *upgrade* (a run over an already-installed copy) uses the
    /// compact minimal UI instead of the full wizard. The first install always
    /// uses the full wizard.
    #[serde(default)]
    pub upgrade_minimal_ui: bool,
    /// Free-form registry entries (HKCU) written at install and removed at
    /// uninstall.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub registry: Vec<RegistryEntry>,
    /// Native DLL plugins bundled in the payload archive.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub plugins: Vec<PluginEntry>,
    /// Show the "uninstall complete" confirmation message box at the end of an
    /// interactive uninstall. Off by default;
    #[serde(default)]
    pub show_uninstall_complete: bool,
    #[serde(default)]
    pub launch_option: LaunchOption,
    /// Feature packs resolved active for this run.
    #[serde(skip)]
    pub active_features: Vec<String>,
}

impl InstallerPayload {
    /// CommonMark EULA source for UI language `lang`: its translation, else
    /// the default `license_text`. `None` (or empty) = built-in placeholder.
    pub fn license_for(&self, lang: &str) -> Option<&str> {
        self.license_texts
            .get(lang)
            .or(self.license_text.as_ref())
            .map(String::as_str)
            .filter(|t| !t.is_empty())
    }
}
