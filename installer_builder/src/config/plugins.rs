// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Gaëtan Dezeiraud, Louis Pinaud

//! `[[plugin]]` entries (native DLL plugins).

use anyhow::{Context, Result};
use common::model::plugin_phase::PluginPhase;
use std::path::PathBuf;

use super::choice::Choice;
use super::file::PluginFileEntry;
use super::ident::IdSet;

/// A validated plugin: its source DLL path + parsed phase.
#[derive(Debug, Clone)]
pub struct ResolvedPlugin {
    pub name: String,
    pub src: PathBuf,
    pub phase: PluginPhase,
    pub required: bool,
    pub ui: bool,
}

/// Convert + validate `[[plugin]]` entries. Names must be safe filename
/// components and unique; phase is `pre-install` or `post-install`.
pub(super) fn build_plugins(raw: Vec<PluginFileEntry>) -> Result<Vec<ResolvedPlugin>> {
    let mut names = IdSet::new("plugin", "name");
    (1..)
        .zip(raw)
        .map(|(n, p)| {
            let name = names.insert(n, &p.name)?;
            let phase = PluginPhase::from_word(&p.phase)
                .with_context(|| format!("plugin #{n} ('{name}')"))?;
            Ok(ResolvedPlugin {
                name,
                src: p.dll,
                phase,
                required: p.required,
                ui: p.ui,
            })
        })
        .collect()
}
