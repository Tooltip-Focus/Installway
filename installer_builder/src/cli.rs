// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Gaëtan Dezeiraud, Louis Pinaud

//! Command-line definitions (clap). The `pack` options are also the `pack.toml`
//! schema; [`crate::config::PackArgs::resolve`] merges and validates the two.

use crate::config::file::{FeatureFileEntry, PluginFileEntry, RegFileEntry, ShortcutFileEntry};
use clap::builder::{StringValueParser, TypedValueParser};
use clap::{Parser, Subcommand};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::path::PathBuf;

#[derive(Parser, Debug)]
#[command(author, version, about = "Build installer .exe with embedded payload")]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Generate an Ed25519 signing keypair.
    Keygen(KeygenArgs),
    /// Build an installer .exe with an embedded payload.
    Pack(Box<PackOptions>),
}

#[derive(clap::Args, Debug)]
pub struct KeygenArgs {
    /// Output directory for `priv.key` + `pub.key`.
    #[arg(short, long)]
    pub out: PathBuf,
}

/// `pack` options, from the CLI or from a `--config <file.toml>` with the same
/// names in snake_case. Every value is optional here: required ones are checked
/// once merged. Unknown TOML keys are rejected to catch typos.
#[derive(clap::Args, Deserialize, Debug, Default)]
#[serde(default, deny_unknown_fields)]
pub struct PackOptions {
    /// TOML config file supplying any of the options below. CLI args override it.
    #[arg(long, value_name = "FILE.toml")]
    #[serde(skip)]
    pub config: Option<PathBuf>,

    /// Product display name. The human-facing name.
    #[arg(short, long)]
    pub product: Option<String>,

    /// Registry-safe internal id, distinct from the display `--product`. Drives
    /// the HKCU Uninstall key, association ProgIDs, the per-user data folder and
    /// upgrade detection. Must match `^[A-Za-z][A-Za-z0-9._-]{0,49}$`; keep it
    /// stable across versions.
    #[arg(long)]
    pub product_id: Option<String>,

    /// Publisher / vendor name. Used for the per-user uninstall data folder
    /// %LOCALAPPDATA%\<publisher>\Uninstall\<product> and the Add/Remove
    /// Programs "Publisher" field.
    #[arg(long)]
    pub publisher: Option<String>,

    // Config-file only.
    #[arg(skip)]
    pub hintway_tenant_id: Option<String>,

    /// New version string (e.g. "1.0.1").
    #[arg(long)]
    pub to_version: Option<String>,

    /// Source dir containing the new version files.
    #[arg(long)]
    pub input: Option<PathBuf>,

    /// Previous version dir (for patch mode).
    #[arg(long)]
    pub from_dir: Option<PathBuf>,

    /// Previous version string (for patch mode).
    #[arg(long)]
    pub from_version: Option<String>,

    /// Main executable path relative to product root (e.g. "app.exe").
    #[arg(short, long)]
    pub exe: Option<String>,

    /// Optional path to a UTF-8 plain-text or CommonMark license file.
    #[arg(long)]
    pub license: Option<PathBuf>,

    /// License translation for one UI language, format `LANG=FILE` (e.g.
    /// `fr=EULA-fr.md`). Repeatable. Shown instead of `--license` when the
    /// installer runs in that language. Overrides the same language from the
    /// config file's `licenses` table.
    #[arg(long = "license-lang", value_name = "LANG=FILE")]
    #[serde(skip)]
    pub license_lang: Vec<String>,

    // Config-file only: license translations, `{ fr = "EULA-fr.txt", ... }`.
    #[arg(skip)]
    pub licenses: BTreeMap<String, PathBuf>,

    /// Optional PNG painted across the installer's header strip (replacing the
    /// default flat gray card).
    #[arg(long, value_name = "FILE.png")]
    pub banner: Option<PathBuf>,

    /// Optional dark-theme variant of `--banner`, shown by the WinUI wizard when
    /// Windows runs dark. Without it, `--banner` serves both themes.
    #[arg(long, value_name = "FILE.png")]
    pub banner_dark: Option<PathBuf>,

    /// File association, format `.ext:Description`. Repeatable. Replaces (not
    /// merges with) any `assoc` list from the config file when given.
    // Raw so `build_assoc_entries` can report precise errors.
    #[arg(
        long = "assoc",
        value_name = ".ext:Description",
        value_parser = StringValueParser::new().map(toml::Value::String)
    )]
    pub assoc: Vec<toml::Value>,

    /// Dev: reinstall from scratch (skip from-version check, rewrite all files,
    /// remove orphans).
    #[arg(long)]
    pub force_reinstall: bool,

    /// Maximum payload compression threads. Omit to use every CPU.
    #[arg(long, value_name = "N")]
    pub pak_workers: Option<NonZeroU32>,

    /// Remove unknown/leftover files (not in this build) on a Full install, so
    /// an upgrade or reinstall from a full version leaves a clean directory.
    /// Known files are still hash-skipped. Ignored for patch payloads.
    #[arg(long)]
    pub purge_unknown_files: bool,

    /// Hide the License page in the interactive installer.
    #[arg(long)]
    pub skip_license: bool,

    /// Hide the Choose-location page; install straight to the default path.
    #[arg(long)]
    pub skip_path: bool,

    /// Let the setup be run with `--force-show-path-window` to show the
    /// Choose-location page hidden by `--skip-path`. Off by default.
    #[arg(long)]
    pub allow_force_path_window_state: bool,

    /// Non-empty-folder guard on the Choose-location page: `enforce` (block a
    /// fresh install into any non-empty folder), `default-dir-only` (allow only
    /// the build-time default dir to be non-empty) or `bypass` (allow any).
    /// Default `enforce`.
    #[arg(long, value_name = "enforce|default-dir-only|bypass")]
    pub install_dir_restriction: Option<String>,

    /// What the uninstaller removes from the install folder: `purge` (the
    /// whole folder) or `tracked` (the tracked files, then the folders the
    /// installer created once empty). Default `purge`.
    #[arg(long, value_name = "purge|tracked")]
    pub uninstall_dir_policy: Option<String>,

    /// Use the compact minimal UI for upgrades. Optional.
    #[arg(long)]
    pub upgrade_minimal_ui: bool,

    /// Show the "uninstall complete" confirmation message box at the end of an
    /// interactive uninstall. Off by default.
    #[arg(long)]
    pub show_uninstall_complete: bool,

    /// Behaviour of the "launch now" checkbox on the installer's final page:
    /// `checked` (visible + ticked), `unchecked` (visible, not ticked) or
    /// `hidden` (no checkbox). Default `checked`.
    #[arg(long, value_name = "checked|unchecked|hidden")]
    pub launch_option: Option<String>,

    /// Default install dir the UI proposes (per-app). May contain `%VAR%` env
    /// tokens, e.g. `%LOCALAPPDATA%\Programs\MyApp` or `C:\Games\MyApp`.
    #[arg(long, value_name = "DIR")]
    pub default_install_dir: Option<String>,

    /// Path to the Ed25519 private key file.
    #[arg(long)]
    pub priv_key: Option<PathBuf>,

    /// Ed25519 private key as a hex string.
    /// Mutually exclusive with `--priv-key`.
    #[arg(long, conflicts_with = "priv_key")]
    pub priv_key_literal: Option<String>,

    /// Path to the Ed25519 public key file. Required only in toolchain mode.
    #[arg(long)]
    pub pub_key: Option<PathBuf>,

    /// Ed25519 public key as a hex string.
    /// Mutually exclusive with `--pub-key`.
    #[arg(long, conflicts_with = "pub_key")]
    pub pub_key_literal: Option<String>,

    /// Prebuilt installer stub (`installer.exe`) with the key already compiled
    /// in. Requires `--uninstaller`; no Rust toolchain needed.
    #[arg(long)]
    pub installer_stub: Option<PathBuf>,

    /// Prebuilt uninstaller (`uninstall.exe`), paired with `--installer-stub`.
    #[arg(long)]
    pub uninstaller: Option<PathBuf>,

    /// Output installer .exe path.
    #[arg(short, long)]
    pub out: Option<PathBuf>,

    /// Skip rebuilding the installer crate if the stub already exists.
    #[arg(long)]
    pub reuse_stub: bool,

    // Config-file only: the `[[registry]]`, `[[plugin]]`, `[[shortcut]]` and
    // `[[feature]]` tables, and how an upgrade seeds the active features:
    // `sticky` (default, keep the installed set) or `override` (this build's).
    #[arg(skip)]
    pub registry: Vec<RegFileEntry>,
    #[arg(skip)]
    #[serde(rename = "plugin")]
    pub plugins: Vec<PluginFileEntry>,
    #[arg(skip)]
    #[serde(rename = "shortcut")]
    pub shortcuts: Vec<ShortcutFileEntry>,
    #[arg(skip)]
    #[serde(rename = "feature")]
    pub features: Vec<FeatureFileEntry>,
    #[arg(skip)]
    pub feature_mode: Option<String>,
}
