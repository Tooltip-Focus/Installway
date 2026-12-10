// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Gaëtan Dezeiraud, Louis Pinaud

//! `[[feature]]` packs and the `[[shortcut]]` entries that may reference them.

use anyhow::{Result, anyhow, bail};
use common::model::shortcut_entry::ShortcutEntry;
use std::collections::HashMap;

use super::file::{FeatureFileEntry, ShortcutFileEntry};
use super::ident::IdSet;

/// A validated feature pack: its id, the path globs that belong to it, and
/// whether it is enabled by default on a fresh install.
#[derive(Debug, Clone)]
pub struct ResolvedFeature {
    pub id: String,
    pub paths: Vec<String>,
    pub default_enabled: bool,
}

/// Convert + validate `[[feature]]` entries. Ids must be non-empty, unique
/// (case-insensitive) and ASCII letters/digits/`-`/`_`; each needs ≥1 path glob.
pub(super) fn build_features(raw: Vec<FeatureFileEntry>) -> Result<Vec<ResolvedFeature>> {
    let mut ids = IdSet::new("feature", "id");
    (1..)
        .zip(raw)
        .map(|(n, f)| {
            let id = ids.insert(n, &f.id)?;
            let paths: Vec<String> = f
                .paths
                .into_iter()
                .map(|p| p.trim().replace('\\', "/"))
                .filter(|p| !p.is_empty())
                .collect();
            if paths.is_empty() {
                bail!("feature #{n} ('{id}'): needs at least one non-empty path");
            }
            Ok(ResolvedFeature {
                id,
                paths,
                default_enabled: f.default,
            })
        })
        .collect()
}

/// Convert + validate `[[shortcut]]` entries. `dir`, `name` and `target` must
/// be non-empty; `name` must be a single filename component (no path separators
/// or characters illegal on Windows), since it becomes `<name>.lnk`. A non-empty
/// `feature` must reference a declared `[[feature]]` id (case-insensitive) and is
/// canonicalized to that id so it matches the runtime `active_features`.
pub(super) fn build_shortcuts(
    raw: Vec<ShortcutFileEntry>,
    features: &[ResolvedFeature],
) -> Result<Vec<ShortcutEntry>> {
    // Lowercased feature id -> canonical id, for case-insensitive lookup.
    let feature_ids: HashMap<String, &str> = features
        .iter()
        .map(|f| (f.id.to_ascii_lowercase(), f.id.as_str()))
        .collect();
    (1..)
        .zip(raw)
        .map(|(n, s)| {
            let dir = s.dir.trim().to_string();
            let name = s.name.trim().to_string();
            let target = s.target.trim().to_string();
            if dir.is_empty() {
                bail!("shortcut #{n}: empty dir");
            }
            if name.is_empty() {
                bail!("shortcut #{n}: empty name");
            }
            if target.is_empty() {
                bail!("shortcut #{n} ('{name}'): empty target");
            }
            if name.contains(['\\', '/', ':', '*', '?', '"', '<', '>', '|']) {
                bail!(
                    "shortcut #{n} ('{name}'): name must be a single filename \
                     (no \\ / : * ? \" < > |)"
                );
            }
            let feature = match s.feature.trim() {
                "" => String::new(),
                raw_feature => feature_ids
                    .get(&raw_feature.to_ascii_lowercase())
                    .map(|id| id.to_string())
                    .ok_or_else(|| {
                        anyhow!(
                            "shortcut #{n} ('{name}'): unknown feature '{raw_feature}' \
                             (declare a matching [[feature]] or leave it empty)"
                        )
                    })?,
            };
            Ok(ShortcutEntry {
                dir,
                name,
                target,
                args: s.args,
                feature,
            })
        })
        .collect()
}
