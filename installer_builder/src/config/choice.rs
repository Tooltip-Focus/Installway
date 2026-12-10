// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Gaëtan Dezeiraud, Louis Pinaud

//! Settings written as one of a fixed set of words (`--launch-option`, ...).

use anyhow::{Result, anyhow};
use common::model::feature_mode::FeatureMode;
use common::model::install_dir_restriction::InstallDirRestriction;
use common::model::launch_option::LaunchOption;
use common::model::plugin_phase::PluginPhase;
use common::model::uninstall_dir_policy::UninstallDirPolicy;

/// A setting written as one of a fixed set of words, in the CLI or `pack.toml`.
pub(super) trait Choice: Copy + Default + 'static {
    /// The setting's name, for error messages.
    const NAME: &'static str;
    /// Each accepted word, `-`-separated, with its value.
    const WORDS: &'static [(&'static str, Self)];

    /// The value `word` names: case-insensitive, `_` and `-` interchangeable.
    fn from_word(word: &str) -> Result<Self> {
        let word = word.trim().to_ascii_lowercase().replace('_', "-");
        Self::WORDS
            .iter()
            .find(|(w, _)| *w == word)
            .map(|&(_, value)| value)
            .ok_or_else(|| {
                let words: Vec<&str> = Self::WORDS.iter().map(|(w, _)| *w).collect();
                anyhow!("unknown {} '{word}' ({})", Self::NAME, words.join(" | "))
            })
    }
}

impl Choice for FeatureMode {
    const NAME: &'static str = "feature-mode";
    const WORDS: &'static [(&'static str, Self)] =
        &[("sticky", Self::Sticky), ("override", Self::Override)];
}

impl Choice for InstallDirRestriction {
    const NAME: &'static str = "install-dir-restriction";
    const WORDS: &'static [(&'static str, Self)] = &[
        ("enforce", Self::Enforce),
        ("default-dir-only", Self::DefaultDirOnly),
        ("bypass", Self::Bypass),
    ];
}

impl Choice for UninstallDirPolicy {
    const NAME: &'static str = "uninstall-dir-policy";
    const WORDS: &'static [(&'static str, Self)] =
        &[("purge", Self::Purge), ("tracked", Self::Tracked)];
}

impl Choice for LaunchOption {
    const NAME: &'static str = "launch-option";
    const WORDS: &'static [(&'static str, Self)] = &[
        ("checked", Self::Checked),
        ("unchecked", Self::Unchecked),
        ("hidden", Self::Hidden),
    ];
}

impl Choice for PluginPhase {
    const NAME: &'static str = "phase";
    const WORDS: &'static [(&'static str, Self)] = &[
        ("pre-install", Self::PreInstall),
        ("post-install", Self::PostInstall),
    ];
}

/// Parse an optional [`Choice`]. Absent → the type's default, the same value
/// the payload falls back to when the field is missing.
pub(super) fn parse_choice<T: Choice>(v: Option<String>) -> Result<T> {
    v.map_or_else(|| Ok(T::default()), |word| T::from_word(&word))
}
