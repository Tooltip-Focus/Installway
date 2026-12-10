// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Gaëtan Dezeiraud, Louis Pinaud

//! `[[registry]]` entries.

use anyhow::{Result, anyhow, bail};
use common::model::registry_entry::RegistryEntry;
use common::model::registry_kind::RegistryKind;
use common::model::registry_value::RegistryValue;

use super::file::RegFileEntry;

/// Hives a `[[registry]]` entry may write to.
const HIVES: [&str; 2] = ["HKCU", "HKLM"];

/// Convert + validate `[[registry]]` entries. HKCU or HKLM (HKLM needs an
/// elevated / machine-wide install); type/value must agree; key non-empty and
/// not starting with `\`.
pub(super) fn build_registry(raw: Vec<RegFileEntry>) -> Result<Vec<RegistryEntry>> {
    (1..)
        .zip(raw)
        .map(|(n, e)| {
            let hive = HIVES
                .into_iter()
                .find(|h| e.hive.eq_ignore_ascii_case(h))
                .ok_or_else(|| {
                    anyhow!(
                        "registry #{n}: hive '{}' unsupported (HKCU or HKLM)",
                        e.hive
                    )
                })?;
            let key = e.key.trim().to_string();
            if key.is_empty() {
                bail!("registry #{n}: empty key");
            }
            if key.starts_with('\\') {
                bail!("registry #{n}: key must not start with '\\'");
            }
            let kind = match e.kind.to_ascii_lowercase().as_str() {
                "sz" => RegistryKind::Sz,
                "expand_sz" => RegistryKind::ExpandSz,
                "dword" => RegistryKind::Dword,
                "qword" => RegistryKind::Qword,
                "multi_sz" => RegistryKind::MultiSz,
                "binary" => RegistryKind::Binary,
                other => bail!("registry #{n}: unknown type '{other}'"),
            };
            let value = convert_reg_value(kind, &e.value).ok_or_else(|| {
                anyhow!(
                    "registry #{n} ('{key}'): value does not match type '{}'",
                    e.kind
                )
            })?;
            Ok(RegistryEntry {
                hive: hive.to_string(),
                key,
                name: e.name,
                kind,
                value,
            })
        })
        .collect()
}

/// The registry value `v` holds for `kind`, or `None` if they disagree.
fn convert_reg_value(kind: RegistryKind, v: &toml::Value) -> Option<RegistryValue> {
    match kind {
        RegistryKind::Sz | RegistryKind::ExpandSz => {
            Some(RegistryValue::Text(v.as_str()?.to_string()))
        }
        RegistryKind::Binary => {
            let s = v.as_str()?;
            (s.len() % 2 == 0 && s.bytes().all(|b| b.is_ascii_hexdigit()))
                .then(|| RegistryValue::Text(s.to_string()))
        }
        RegistryKind::Dword => {
            let n = v.as_integer()?;
            (0..=u32::MAX as i64)
                .contains(&n)
                .then_some(RegistryValue::Int(n as u64))
        }
        RegistryKind::Qword => {
            let n = v.as_integer()?;
            (n >= 0).then_some(RegistryValue::Int(n as u64))
        }
        RegistryKind::MultiSz => {
            let arr = v.as_array()?;
            arr.iter()
                .map(|it| it.as_str().map(str::to_string))
                .collect::<Option<Vec<_>>>()
                .map(RegistryValue::List)
        }
    }
}
