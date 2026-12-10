// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Gaëtan Dezeiraud, Louis Pinaud

//! License translations (`licenses` table + `--license-lang`).

use anyhow::{Result, anyhow, bail};
use std::collections::BTreeMap;
use std::path::PathBuf;

/// Merge the config `licenses` table with `--license-lang LANG=FILE` (CLI
/// wins per language). Codes must name a bundled UI locale, so a typo fails
/// here instead of silently never showing.
pub(super) fn build_licenses(
    file: BTreeMap<String, PathBuf>,
    cli: impl IntoIterator<Item = String>,
) -> Result<BTreeMap<String, PathBuf>> {
    let cli = cli.into_iter().map(|s| {
        s.split_once('=')
            .map(|(lang, path)| (lang.to_string(), PathBuf::from(path.trim())))
            .ok_or_else(|| anyhow!("bad --license-lang '{s}': expected LANG=FILE"))
    });
    file.into_iter()
        .map(Ok)
        .chain(cli)
        .map(|entry| {
            let (lang, path) = entry?;
            let code = lang.trim().to_ascii_lowercase();
            if common::i18n::Translator::for_lang(&code).lang() != code {
                bail!("license language '{lang}' is not a supported UI language");
            }
            Ok((code, path))
        })
        .collect()
}
