// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Gaëtan Dezeiraud, Louis Pinaud

//! `pack` configuration: merges the CLI ([`crate::cli::PackCli`]) over an
//! optional `pack.toml` ([`file::PackFile`]) and validates the result into
//! [`PackArgs`]. CLI > TOML > default.

mod assoc;
mod choice;
mod features;
mod file;
mod ident;
mod licenses;
mod plugins;
mod registry;

#[cfg(test)]
mod tests;

pub use assoc::AssocEntry;
pub(crate) use assoc::parse_assocs;
pub use features::ResolvedFeature;
pub use plugins::ResolvedPlugin;

use anyhow::{Context, Result, bail, ensure};
use common::model::feature_mode::FeatureMode;
use common::model::install_dir_restriction::InstallDirRestriction;
use common::model::launch_option::LaunchOption;
use common::model::registry_entry::RegistryEntry;
use common::model::shortcut_entry::ShortcutEntry;
use common::model::uninstall_dir_policy::UninstallDirPolicy;
use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::path::PathBuf;

use crate::cli::PackCli;
use assoc::build_assoc_entries;
use choice::parse_choice;
use features::{build_features, build_shortcuts};
use file::PackFile;
use licenses::build_licenses;
use plugins::build_plugins;
use registry::build_registry;

/// Fully resolved `pack` options consumed by `pack::run`. CLI > TOML > default.
#[derive(Debug, Clone)]
pub struct PackArgs {
    pub product: String,
    pub product_id: String,
    pub publisher: String,
    pub hintway_tenant_id: Option<String>,
    pub to_version: String,
    pub input: PathBuf,
    pub from_dir: Option<PathBuf>,
    pub from_version: Option<String>,
    pub exe: Option<String>,
    pub license: Option<PathBuf>,
    /// License translations by validated 2-letter language code.
    pub licenses: BTreeMap<String, PathBuf>,
    pub banner: Option<PathBuf>,
    pub banner_dark: Option<PathBuf>,
    pub assoc: Vec<AssocEntry>,
    pub min_installer_version: String,
    pub force_reinstall: bool,
    pub pak_workers: Option<NonZeroU32>,
    pub purge_unknown_files: bool,
    pub skip_license: bool,
    pub skip_path: bool,
    pub allow_force_path_window_state: bool,
    pub install_dir_restriction: InstallDirRestriction,
    pub uninstall_dir_policy: UninstallDirPolicy,
    pub upgrade_minimal_ui: bool,
    pub show_uninstall_complete: bool,
    pub launch_option: LaunchOption,
    pub default_install_dir: Option<String>,
    pub priv_key: Option<PathBuf>,
    pub priv_key_literal: Option<String>,
    pub pub_key: Option<PathBuf>,
    pub pub_key_literal: Option<String>,
    pub installer_stub: Option<PathBuf>,
    pub uninstaller: Option<PathBuf>,
    pub out: PathBuf,
    pub reuse_stub: bool,
    pub registry: Vec<RegistryEntry>,
    pub plugins: Vec<ResolvedPlugin>,
    pub shortcuts: Vec<ShortcutEntry>,
    pub features: Vec<ResolvedFeature>,
    pub feature_mode: FeatureMode,
}

impl PackArgs {
    /// Merge the CLI over an optional TOML config and validate required fields.
    pub fn resolve(cli: PackCli) -> Result<PackArgs> {
        let file = PackFile::load(cli.config.as_deref())?;

        let priv_key = cli.priv_key.or(file.priv_key);
        let priv_key_literal = cli.priv_key_literal.or(file.priv_key_literal);
        if priv_key.is_none() && priv_key_literal.is_none() {
            bail!("missing private key: pass --priv-key <path> or --priv-key-literal <hex>");
        }

        let product_id = required("product-id", cli.product_id, file.product_id)?;
        validate_product_id(&product_id)?;
        let publisher = required("publisher", cli.publisher, file.publisher)?;
        if publisher.trim().is_empty() {
            bail!("--publisher must not be empty");
        }
        let hintway_tenant_id = file
            .hintway_tenant_id
            .map(|tenant_id| tenant_id.trim().to_string());
        if hintway_tenant_id.as_deref() == Some("") {
            bail!("'hintway_tenant_id' must not be empty");
        }

        // Features: shortcuts may reference them by id (validated below).
        let features = build_features(file.features)?;

        Ok(PackArgs {
            product: required("product", cli.product, file.product)?,
            product_id,
            publisher,
            hintway_tenant_id,
            to_version: required("to-version", cli.to_version, file.to_version)?,
            input: required("input", cli.input, file.input)?,
            exe: cli.exe.or(file.exe),
            priv_key,
            priv_key_literal,
            out: required("out", cli.out, file.out)?,

            from_dir: cli.from_dir.or(file.from_dir),
            from_version: cli.from_version.or(file.from_version),
            license: cli.license.or(file.license),
            licenses: build_licenses(file.licenses, cli.license_lang)?,
            banner: cli.banner.or(file.banner),
            banner_dark: cli.banner_dark.or(file.banner_dark),
            default_install_dir: cli.default_install_dir.or(file.default_install_dir),
            pub_key: cli.pub_key.or(file.pub_key),
            pub_key_literal: cli.pub_key_literal.or(file.pub_key_literal),
            installer_stub: cli.installer_stub.or(file.installer_stub),
            uninstaller: cli.uninstaller.or(file.uninstaller),

            // CLI list replaces the file list when present.
            assoc: if cli.assoc.is_empty() {
                build_assoc_entries(file.assoc)?
            } else {
                cli.assoc.into_iter().map(AssocEntry::Short).collect()
            },
            min_installer_version: cli
                .min_installer_version
                .or(file.min_installer_version)
                .unwrap_or_else(|| "1.0.0".to_string()),
            // Boolean flags: either source can turn them on.
            force_reinstall: cli.force_reinstall || file.force_reinstall,
            pak_workers: cli.pak_workers.or(file.pak_workers),
            purge_unknown_files: cli.purge_unknown_files || file.purge_unknown_files,
            skip_license: cli.skip_license || file.skip_license,
            skip_path: cli.skip_path || file.skip_path,
            allow_force_path_window_state: cli.allow_force_path_window_state
                || file.allow_force_path_window_state,
            install_dir_restriction: parse_choice(
                cli.install_dir_restriction.or(file.install_dir_restriction),
            )?,
            uninstall_dir_policy: parse_choice(
                cli.uninstall_dir_policy.or(file.uninstall_dir_policy),
            )?,
            upgrade_minimal_ui: cli.upgrade_minimal_ui || file.upgrade_minimal_ui,
            show_uninstall_complete: cli.show_uninstall_complete || file.show_uninstall_complete,
            launch_option: parse_choice(cli.launch_option.or(file.launch_option))?,
            reuse_stub: cli.reuse_stub || file.reuse_stub,
            registry: build_registry(file.registry)?,
            plugins: build_plugins(file.plugins)?,
            shortcuts: build_shortcuts(file.shortcuts, &features)?,
            features,
            feature_mode: parse_choice(file.feature_mode)?,
        })
    }
}

/// `cli` if set, else `file`; an error naming `--{name}` if neither is.
fn required<T>(name: &str, cli: Option<T>, file: Option<T>) -> Result<T> {
    cli.or(file)
        .with_context(|| format!("missing '{name}' (pass --{name} or set it in --config)"))
}

/// Validate the registry-safe internal id: starts with an ASCII letter, then
/// ASCII alphanumerics / `.` / `-` / `_`, length 1..=50. Keeps it usable as an
/// HKCU subkey name and an association ProgID prefix.
fn validate_product_id(id: &str) -> Result<()> {
    let ok_len = (1..=50).contains(&id.len());
    let mut chars = id.chars();
    let ok_first = chars.next().is_some_and(|c| c.is_ascii_alphabetic());
    let ok_rest = chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
    ensure!(
        ok_len && ok_first && ok_rest,
        "invalid --product-id '{id}': must be 1-50 chars, start with an ASCII \
         letter, and contain only ASCII letters, digits, '.', '-' or '_' \
         (registry- and ProgID-safe)"
    );
    Ok(())
}
