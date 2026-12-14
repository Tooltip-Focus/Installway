// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Gaëtan Dezeiraud, Louis Pinaud

//! Ids shared by `[[feature]]` and `[[plugin]]` tables.

use anyhow::{Result, bail};
use std::collections::HashSet;

/// Validates the ids of one kind of table: non-empty, ASCII letters, digits,
/// `-` or `_`, and unique case-insensitively.
pub(super) struct IdSet {
    /// Table kind for error messages (`feature`, `plugin`).
    kind: &'static str,
    /// Id field name for error messages (`id`, `name`).
    field: &'static str,
    seen: HashSet<String>,
}

impl IdSet {
    pub(super) fn new(kind: &'static str, field: &'static str) -> Self {
        Self {
            kind,
            field,
            seen: HashSet::new(),
        }
    }

    /// Check entry `n`'s raw id and return it trimmed.
    pub(super) fn insert(&mut self, n: usize, raw: &str) -> Result<String> {
        let (kind, field) = (self.kind, self.field);
        let id = raw.trim();
        if id.is_empty() {
            bail!("{kind} #{n}: empty {field}");
        }
        if !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            bail!("{kind} #{n} ('{id}'): {field} must be ASCII letters, digits, '-' or '_'");
        }
        if !self.seen.insert(id.to_ascii_lowercase()) {
            bail!("{kind} #{n}: duplicate {field} '{id}'");
        }
        Ok(id.to_string())
    }
}
