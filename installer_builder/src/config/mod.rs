// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Gaëtan Dezeiraud, Louis Pinaud

//! `pack` configuration: merges the CLI over an optional `pack.toml` (both read
//! as [`PackOptions`]) and validates the result into [`PackArgs`].
//! CLI > TOML > default.

mod assoc;
mod features;
pub(crate) mod file;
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

use anyhow::{Context, Result, anyhow, bail, ensure};
use clap::ValueEnum;
use common::model::feature_mode::FeatureMode;
use common::model::install_dir_restriction::InstallDirRestriction;
use common::model::launch_option::LaunchOption;
use common::model::registry_entry::RegistryEntry;
use common::model::shortcut_entry::ShortcutEntry;
use common::model::uninstall_dir_policy::UninstallDirPolicy;
use std::collections::BTreeMap;
use std::mem::take;
use std::path::PathBuf;

use crate::cli::PackOptions;
use assoc::build_assoc_entries;
use features::{build_features, build_shortcuts};
use licenses::build_licenses;
use plugins::build_plugins;
use registry::build_registry;

/// Fully resolved `pack` options consumed by `pack::run`. CLI > TOML > default.
#[derive(Debug)]
pub struct PackArgs {
    /// The merged options that need no validation. The ones below are taken
    /// out of it, so read them here.
    pub opts: PackOptions,
    pub product: String,
    pub product_id: String,
    pub publisher: String,
    pub to_version: String,
    pub input: PathBuf,
    pub out: PathBuf,
    /// License translations by validated 2-letter language code.
    pub licenses: BTreeMap<String, PathBuf>,
    pub assoc: Vec<AssocEntry>,
    pub install_dir_restriction: InstallDirRestriction,
    pub uninstall_dir_policy: UninstallDirPolicy,
    pub launch_option: LaunchOption,
    pub registry: Vec<RegistryEntry>,
    pub plugins: Vec<ResolvedPlugin>,
    pub shortcuts: Vec<ShortcutEntry>,
    pub features: Vec<ResolvedFeature>,
    pub feature_mode: FeatureMode,
}

impl PackArgs {
    /// Merge the CLI over an optional TOML config and validate required fields.
    pub fn resolve(cli: PackOptions) -> Result<PackArgs> {
        let file = PackOptions::load(cli.config.as_deref())?;
        let mut opts = merge(cli, file);

        if opts.priv_key.is_none() && opts.priv_key_literal.is_none() {
            bail!("missing private key: pass --priv-key <path> or --priv-key-literal <hex>");
        }

        let product_id = required("product-id", opts.product_id.take())?;
        validate_product_id(&product_id)?;
        let publisher = required("publisher", opts.publisher.take())?;
        if publisher.trim().is_empty() {
            bail!("--publisher must not be empty");
        }
        if let Some(id) = &mut opts.hintway_tenant_id {
            *id = id.trim().to_string();
            ensure!(!id.is_empty(), "'hintway_tenant_id' must not be empty");
        }

        // Features: shortcuts may reference them by id (validated below).
        let features = build_features(take(&mut opts.features))?;

        Ok(PackArgs {
            product: required("product", opts.product.take())?,
            product_id,
            publisher,
            to_version: required("to-version", opts.to_version.take())?,
            input: required("input", opts.input.take())?,
            out: required("out", opts.out.take())?,
            licenses: build_licenses(take(&mut opts.licenses), take(&mut opts.license_lang))?,
            assoc: build_assoc_entries(take(&mut opts.assoc))?,
            install_dir_restriction: parse_choice(
                "install-dir-restriction",
                opts.install_dir_restriction.take(),
            )?,
            uninstall_dir_policy: parse_choice(
                "uninstall-dir-policy",
                opts.uninstall_dir_policy.take(),
            )?,
            launch_option: parse_choice("launch-option", opts.launch_option.take())?,
            registry: build_registry(take(&mut opts.registry))?,
            plugins: build_plugins(take(&mut opts.plugins))?,
            shortcuts: build_shortcuts(take(&mut opts.shortcuts), &features)?,
            features,
            feature_mode: parse_choice("feature-mode", opts.feature_mode.take())?,
            opts,
        })
    }
}

/// The CLI over the file. Every option is listed under its rule: a new one that
/// is not does not compile.
fn merge(cli: PackOptions, file: PackOptions) -> PackOptions {
    macro_rules! merge {
        (cli_wins: $($o:ident)*; either_on: $($b:ident)*; cli_only: $($c:ident)*; file_only: $($f:ident)*;) => {
            PackOptions {
                $($o: cli.$o.or(file.$o),)*
                $($b: cli.$b || file.$b,)*
                $($c: cli.$c,)*
                $($f: file.$f,)*
                // The CLI list replaces the file's when given.
                assoc: if cli.assoc.is_empty() { file.assoc } else { cli.assoc },
            }
        };
    }
    merge! {
        cli_wins: product product_id publisher to_version input from_dir from_version exe license
            banner banner_dark pak_workers install_dir_restriction uninstall_dir_policy
            launch_option default_install_dir priv_key priv_key_literal pub_key pub_key_literal
            installer_stub uninstaller out;
        either_on: force_reinstall purge_unknown_files skip_license skip_path
            allow_force_path_window_state upgrade_minimal_ui show_uninstall_complete reuse_stub;
        cli_only: config license_lang;
        file_only: hintway_tenant_id licenses registry plugins shortcuts features feature_mode;
    }
}

/// The value, or an error naming `--{name}`.
fn required<T>(name: &str, value: Option<T>) -> Result<T> {
    value.with_context(|| format!("missing '{name}' (pass --{name} or set it in --config)"))
}

/// Parse the setting `name`, one of a fixed set of words: case-insensitive, `_`
/// and `-` interchangeable. Absent → the type's default, the same value the
/// payload falls back to when the field is missing.
fn parse_choice<T: ValueEnum + Default>(name: &str, word: Option<String>) -> Result<T> {
    let Some(word) = word else {
        return Ok(T::default());
    };
    let word = word.trim().to_ascii_lowercase().replace('_', "-");
    T::from_str(&word, false).map_err(|_| {
        let words: Vec<_> = T::value_variants()
            .iter()
            .filter_map(|v| Some(v.to_possible_value()?.get_name().to_string()))
            .collect();
        anyhow!("unknown {name} '{word}' ({})", words.join(" | "))
    })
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
