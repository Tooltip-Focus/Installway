// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Gaëtan Dezeiraud, Louis Pinaud

//! `pack.toml` schema: the raw tables as read by serde, before validation.

use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Deserialize;

/// One `[[registry]]` table from the config file. Converted + validated into a
/// [`RegistryEntry`](common::model::registry_entry::RegistryEntry) by
/// [`build_registry`](super::registry::build_registry). `value` is left as a raw `toml::Value`
/// so a string / integer / array can all be accepted per `type`.
#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct RegFileEntry {
    pub hive: String,
    pub key: String,
    #[serde(default)]
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub value: toml::Value,
}

/// One `[[shortcut]]` table from the config file. Converted + validated into a
/// [`ShortcutEntry`](common::model::shortcut_entry::ShortcutEntry) by
/// [`build_shortcuts`](super::features::build_shortcuts).
#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct ShortcutFileEntry {
    pub dir: String,
    pub name: String,
    pub target: String,
    #[serde(default)]
    pub args: String,
    #[serde(default)]
    pub feature: String,
}

/// One `[[plugin]]` table from the config file. Converted + validated into a
/// [`ResolvedPlugin`](super::ResolvedPlugin) by [`build_plugins`](super::plugins::build_plugins).
#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct PluginFileEntry {
    pub name: String,
    pub dll: PathBuf,
    pub phase: String,
    #[serde(default = "default_true")]
    pub required: bool,
    /// Opt-in: this plugin contributes custom wizard pages.
    #[serde(default)]
    pub ui: bool,
}

fn default_true() -> bool {
    true
}

/// One `[[feature]]` table from the config file. Maps a set of path globs to a
/// feature id; files matching are tagged in the manifest. Converted + validated
/// into a [`ResolvedFeature`](super::ResolvedFeature) by
/// [`build_features`](super::features::build_features).
#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct FeatureFileEntry {
    pub id: String,
    pub paths: Vec<String>,
    /// Enabled by default on a fresh install; a plugin can override at runtime.
    #[serde(default)]
    pub default: bool,
}

/// `pack` options as read from a TOML file. Flat keys matching the CLI long
/// names (snake_case). Unknown keys are rejected to catch typos.
#[derive(Deserialize, Debug, Default)]
#[serde(deny_unknown_fields)]
pub struct PackFile {
    pub product: Option<String>,
    pub product_id: Option<String>,
    pub publisher: Option<String>,
    pub hintway_tenant_id: Option<String>,
    pub to_version: Option<String>,
    pub input: Option<PathBuf>,
    pub from_dir: Option<PathBuf>,
    pub from_version: Option<String>,
    pub exe: Option<String>,
    pub license: Option<PathBuf>,
    /// License translations: `{ fr = "EULA-fr.txt", ... }`.
    #[serde(default)]
    pub licenses: BTreeMap<String, PathBuf>,
    pub banner: Option<PathBuf>,
    pub banner_dark: Option<PathBuf>,
    /// Raw so [`build_assoc_entries`](super::assoc::build_assoc_entries) can report precise errors.
    #[serde(default)]
    pub assoc: Vec<toml::Value>,
    pub min_installer_version: Option<String>,
    #[serde(default)]
    pub force_reinstall: bool,
    pub pak_workers: Option<NonZeroU32>,
    #[serde(default)]
    pub purge_unknown_files: bool,
    #[serde(default)]
    pub skip_license: bool,
    #[serde(default)]
    pub skip_path: bool,
    #[serde(default)]
    pub allow_force_path_window_state: bool,
    pub install_dir_restriction: Option<String>,
    pub uninstall_dir_policy: Option<String>,
    #[serde(default)]
    pub upgrade_minimal_ui: bool,
    #[serde(default)]
    pub show_uninstall_complete: bool,
    pub launch_option: Option<String>,
    pub default_install_dir: Option<String>,
    pub priv_key: Option<PathBuf>,
    pub priv_key_literal: Option<String>,
    pub pub_key: Option<PathBuf>,
    pub pub_key_literal: Option<String>,
    pub installer_stub: Option<PathBuf>,
    pub uninstaller: Option<PathBuf>,
    pub out: Option<PathBuf>,
    #[serde(default)]
    pub reuse_stub: bool,
    /// Free-form registry entries (config-file only).
    #[serde(default)]
    pub registry: Vec<RegFileEntry>,
    /// Native DLL plugins (config-file only). `[[plugin]]` tables.
    #[serde(default, rename = "plugin")]
    pub plugins: Vec<PluginFileEntry>,
    /// Shortcuts to create (config-file only). `[[shortcut]]` tables.
    #[serde(default, rename = "shortcut")]
    pub shortcuts: Vec<ShortcutFileEntry>,
    /// Feature packs (config-file only). `[[feature]]` tables mapping path globs
    /// to a feature id; a plugin activates them at install time.
    #[serde(default, rename = "feature")]
    pub features: Vec<FeatureFileEntry>,
    /// How an upgrade seeds the active feature base: `sticky` (default, inherit
    /// the previously-installed set) or `override` (always this build's defaults).
    pub feature_mode: Option<String>,
}

impl PackFile {
    /// Read and parse the TOML config at `path`, or the empty config without one.
    pub(super) fn load(path: Option<&Path>) -> Result<Self> {
        let Some(path) = path else {
            return Ok(Self::default());
        };
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("read config {}", path.display()))?;
        toml::from_str(&text).with_context(|| format!("parse config {}", path.display()))
    }
}
