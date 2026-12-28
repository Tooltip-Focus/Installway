// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Gaëtan Dezeiraud, Louis Pinaud

//! `pack.toml`: the raw tables as read by serde, before validation. The flat
//! keys are [`PackOptions`]'s.

use std::path::{Path, PathBuf};

use crate::cli::PackOptions;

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

impl PackOptions {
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
