// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Gaëtan Dezeiraud, Louis Pinaud

//! File associations: `".ext:Description"` strings or `[[assoc]]` tables.

use anyhow::{Context, Result, anyhow, bail};
use common::model::file_assoc::FileAssoc;
use serde::Deserialize;

/// One `assoc` entry: `".ext:Description"` or an `[[assoc]]` table.
#[derive(Debug, Clone, PartialEq)]
pub enum AssocEntry {
    Short(String),
    Full(AssocTable),
}

/// One `[[assoc]]` table. `icon_index` and `icon_id` are mutually exclusive.
#[derive(Deserialize, Debug, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct AssocTable {
    pub ext: String,
    pub description: String,
    pub icon: Option<String>,
    pub icon_index: Option<i32>,
    pub icon_id: Option<u32>,
}

/// Read the raw `assoc` array: each item is a string or a table.
pub(super) fn build_assoc_entries(raw: Vec<toml::Value>) -> Result<Vec<AssocEntry>> {
    (1..)
        .zip(raw)
        .map(|(n, v)| match v {
            toml::Value::String(s) => Ok(AssocEntry::Short(s)),
            toml::Value::Table(_) => v
                .try_into::<AssocTable>()
                .map(AssocEntry::Full)
                .with_context(|| format!("assoc #{n}")),
            other => bail!(
                "assoc #{n}: expected \".ext:Description\" or a table, got {}",
                other.type_str()
            ),
        })
        .collect()
}

/// Parse `assoc` entries into `FileAssoc`s.
/// Extension is normalized to a leading dot; description may contain colons.
pub(crate) fn parse_assocs(raw: &[AssocEntry]) -> Result<Vec<FileAssoc>> {
    (1..)
        .zip(raw)
        .map(|(n, entry)| match entry {
            AssocEntry::Short(s) => assoc_from_short(s),
            AssocEntry::Full(t) => assoc_from_table(t).with_context(|| format!("assoc #{n}")),
        })
        .collect()
}

fn assoc_from_short(s: &str) -> Result<FileAssoc> {
    let (ext, desc) = s
        .split_once(':')
        .ok_or_else(|| anyhow!("bad --assoc '{s}': expected \".ext:Description\""))?;
    Ok(FileAssoc {
        ext: assoc_ext(ext).with_context(|| format!("bad --assoc '{s}'"))?,
        description: desc.trim().to_string(),
        ..Default::default()
    })
}

fn assoc_ext(raw: &str) -> Result<String> {
    let ext = common::assoc::normalize_ext(raw);
    if ext == "." {
        bail!("empty extension");
    }
    Ok(ext)
}

fn assoc_from_table(t: &AssocTable) -> Result<FileAssoc> {
    let ext = assoc_ext(&t.ext)?;
    let icon_index = match (t.icon_index, t.icon_id) {
        (Some(_), Some(_)) => bail!("{ext}: set icon_index or icon_id, not both"),
        (Some(i), None) if i < 0 => {
            bail!("{ext}: icon_index must be >= 0 (use icon_id for a resource id)")
        }
        (Some(i), None) => i,
        (None, Some(id)) => match i32::try_from(id) {
            Ok(id) if id > 0 => -id,
            _ => bail!("{ext}: icon_id must be 1..={}", i32::MAX),
        },
        (None, None) => 0,
    };
    Ok(FileAssoc {
        ext,
        description: t.description.trim().to_string(),
        icon: t.icon.as_deref().unwrap_or("").trim().to_string(),
        icon_index,
    })
}
