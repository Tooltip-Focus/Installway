// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Gaëtan Dezeiraud, Louis Pinaud

//! Registry values in `HKCU` (per-user) or `HKLM` (machine-wide, needs admin).
//! Removal spares any value changed since we wrote it, and any key still in use.

use crate::model::registry_entry::RegistryEntry;
use crate::model::registry_kind::RegistryKind;
use crate::model::registry_value::RegistryValue;
use std::collections::HashSet;
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WRITE, REG_BINARY, REG_DWORD,
    REG_EXPAND_SZ, REG_MULTI_SZ, REG_OPTION_NON_VOLATILE, REG_QWORD, REG_SZ, REG_VALUE_TYPE,
    RegCreateKeyExW, RegDeleteKeyValueW, RegDeleteKeyW, RegDeleteTreeW, RegOpenKeyExW,
    RegQueryInfoKeyW, RegQueryValueExW, RegSetValueExW,
};
use windows::core::{HSTRING, Owned, PCWSTR, Result};

type Value = (REG_VALUE_TYPE, Vec<u8>);

pub fn write(e: &RegistryEntry) {
    let Some(root) = hive_root(&e.hive) else {
        return;
    };
    let Some(value) = encode(e.kind, &e.value) else {
        crate::log::warn(format!("registry: skip {} (bad value for type)", path(e)));
        return;
    };
    log_outcome("set", e, set_value(root, &e.key, &e.name, &value));
}

pub fn remove_if_ours(e: &RegistryEntry) {
    let Some(root) = hive_root(&e.hive) else {
        return;
    };
    let ours = encode(e.kind, &e.value);
    if ours.is_some() && ours == read_value(root, &e.key, &e.name) {
        log_outcome("remove", e, delete_value(root, &e.key, &e.name));
    }
    prune_empty(root, &e.key);
}

/// Entries of `prior` missing from `current`. Registry names ignore case.
pub fn stale(prior: &[RegistryEntry], current: &[RegistryEntry]) -> Vec<RegistryEntry> {
    let id = |e: &RegistryEntry| [&e.hive, &e.key, &e.name].map(|s| s.to_ascii_lowercase());
    let keep: HashSet<_> = current.iter().map(id).collect();
    prior
        .iter()
        .filter(|e| !keep.contains(&id(e)))
        .cloned()
        .collect()
}

pub fn root(machine: bool) -> HKEY {
    if machine {
        HKEY_LOCAL_MACHINE
    } else {
        HKEY_CURRENT_USER
    }
}

pub fn set_sz(root: HKEY, key: &str, name: &str, value: &str) -> Result<()> {
    set_value(root, key, name, &sz(value))
}

pub fn set_dword(root: HKEY, key: &str, name: &str, value: u32) -> Result<()> {
    set_value(root, key, name, &dword(value))
}

pub(crate) fn is_sz(root: HKEY, key: &str, name: &str, value: &str) -> bool {
    read_value(root, key, name) == Some(sz(value))
}

pub(crate) fn delete_tree(root: HKEY, key: &str) {
    let _ = unsafe { RegDeleteTreeW(root, &HSTRING::from(key)) };
}

fn hive_root(hive: &str) -> Option<HKEY> {
    match hive.to_ascii_uppercase().as_str() {
        "HKCU" => Some(HKEY_CURRENT_USER),
        "HKLM" => Some(HKEY_LOCAL_MACHINE),
        _ => None,
    }
}

fn path(e: &RegistryEntry) -> String {
    let name = if e.name.is_empty() {
        "(Default)"
    } else {
        &e.name
    };
    format!(r"{}\{}\{name}", e.hive.to_ascii_uppercase(), e.key)
}

fn log_outcome(action: &str, e: &RegistryEntry, outcome: Result<()>) {
    match outcome {
        Ok(()) => crate::log::info(format!("registry: {action} {}", path(e))),
        Err(err) => crate::log::warn(format!("registry: could not {action} {}: {err}", path(e))),
    }
}

fn encode(kind: RegistryKind, value: &RegistryValue) -> Option<Value> {
    Some(match (kind, value) {
        (RegistryKind::Sz, RegistryValue::Text(s)) => sz(s),
        (RegistryKind::ExpandSz, RegistryValue::Text(s)) => (REG_EXPAND_SZ, utf16z(s)),
        (RegistryKind::Dword, RegistryValue::Int(n)) => dword(*n as u32),
        (RegistryKind::Qword, RegistryValue::Int(n)) => (REG_QWORD, n.to_le_bytes().into()),
        (RegistryKind::MultiSz, RegistryValue::List(items)) => (REG_MULTI_SZ, multi_sz(items)),
        (RegistryKind::Binary, RegistryValue::Text(hex)) => {
            (REG_BINARY, hex::decode(hex.trim()).ok()?)
        }
        _ => return None,
    })
}

fn sz(s: &str) -> Value {
    (REG_SZ, utf16z(s))
}

fn dword(n: u32) -> Value {
    (REG_DWORD, n.to_le_bytes().into())
}

fn utf16z(s: &str) -> Vec<u8> {
    le_bytes(s.encode_utf16().chain([0]))
}

fn multi_sz(items: &[String]) -> Vec<u8> {
    if items.is_empty() {
        return vec![0; 4];
    }
    let strings = items.iter().flat_map(|s| s.encode_utf16().chain([0]));
    le_bytes(strings.chain([0]))
}

fn le_bytes(units: impl Iterator<Item = u16>) -> Vec<u8> {
    units.flat_map(u16::to_le_bytes).collect()
}

fn set_value(root: HKEY, key: &str, name: &str, (ty, bytes): &Value) -> Result<()> {
    let key = create(root, key)?;
    unsafe { RegSetValueExW(*key, &HSTRING::from(name), None, *ty, Some(bytes)) }.ok()
}

fn read_value(root: HKEY, key: &str, name: &str) -> Option<Value> {
    let key = open(root, key).ok()?;
    let name = HSTRING::from(name);
    let mut ty = REG_VALUE_TYPE::default();
    let mut len = 0;
    unsafe {
        RegQueryValueExW(*key, &name, None, None, None, Some(&mut len))
            .ok()
            .ok()?;
        let mut bytes = vec![0; len as usize];
        RegQueryValueExW(
            *key,
            &name,
            None,
            Some(&mut ty),
            Some(bytes.as_mut_ptr()),
            Some(&mut len),
        )
        .ok()
        .ok()?;
        bytes.truncate(len as usize);
        Some((ty, bytes))
    }
}

fn delete_value(root: HKEY, key: &str, name: &str) -> Result<()> {
    unsafe { RegDeleteKeyValueW(root, &HSTRING::from(key), &HSTRING::from(name)) }.ok()
}

/// Never deletes a top-level key such as `Software`.
fn prune_empty(root: HKEY, mut key: &str) {
    while let Some((parent, _)) = key.rsplit_once('\\')
        && is_empty(root, key)
    {
        let _ = unsafe { RegDeleteKeyW(root, &HSTRING::from(key)) };
        key = parent;
    }
}

fn is_empty(root: HKEY, key: &str) -> bool {
    let Ok(key) = open(root, key) else {
        return false;
    };
    let (mut subkeys, mut values) = (0, 0);
    let rc = unsafe {
        RegQueryInfoKeyW(
            *key,
            None,
            None,
            None,
            Some(&mut subkeys),
            None,
            None,
            Some(&mut values),
            None,
            None,
            None,
            None,
        )
    };
    rc.is_ok() && subkeys == 0 && values == 0
}

fn open(root: HKEY, key: &str) -> Result<Owned<HKEY>> {
    let mut hkey = HKEY::default();
    unsafe {
        RegOpenKeyExW(root, &HSTRING::from(key), None, KEY_READ, &mut hkey).ok()?;
        Ok(Owned::new(hkey))
    }
}

fn create(root: HKEY, key: &str) -> Result<Owned<HKEY>> {
    let mut hkey = HKEY::default();
    unsafe {
        RegCreateKeyExW(
            root,
            &HSTRING::from(key),
            None,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut hkey,
            None,
        )
        .ok()?;
        Ok(Owned::new(hkey))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(kind: RegistryKind, value: RegistryValue) -> RegistryEntry {
        RegistryEntry {
            hive: "HKCU".into(),
            key: r"Software\X".into(),
            name: "v".into(),
            kind,
            value,
        }
    }

    #[test]
    fn failed_write_is_an_error() {
        assert!(set_sz(HKEY::default(), "x", "v", "").is_err());
    }

    #[test]
    fn encode_sz_is_utf16_null_terminated() {
        let (ty, b) = encode(RegistryKind::Sz, &RegistryValue::Text("Hi".into())).unwrap();
        assert_eq!(ty, REG_SZ);
        assert_eq!(b, vec![b'H', 0, b'i', 0, 0, 0]);
    }

    #[test]
    fn encode_dword_and_qword_little_endian() {
        let (ty, b) = encode(RegistryKind::Dword, &RegistryValue::Int(0x0102_0304)).unwrap();
        assert_eq!(ty, REG_DWORD);
        assert_eq!(b, vec![0x04, 0x03, 0x02, 0x01]);
        let (_, q) = encode(RegistryKind::Qword, &RegistryValue::Int(1)).unwrap();
        assert_eq!(q, vec![1, 0, 0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn encode_multi_sz_double_null_terminated() {
        let (ty, b) = encode(
            RegistryKind::MultiSz,
            &RegistryValue::List(vec!["a".into(), "b".into()]),
        )
        .unwrap();
        assert_eq!(ty, REG_MULTI_SZ);
        // "a\0" "b\0" "\0"
        assert_eq!(b, vec![b'a', 0, 0, 0, b'b', 0, 0, 0, 0, 0]);
    }

    #[test]
    fn encode_binary_decodes_hex() {
        let (ty, b) = encode(
            RegistryKind::Binary,
            &RegistryValue::Text("DEADbeef".into()),
        )
        .unwrap();
        assert_eq!(ty, REG_BINARY);
        assert_eq!(b, vec![0xDE, 0xAD, 0xBE, 0xEF]);
        assert!(encode(RegistryKind::Binary, &RegistryValue::Text("XYZ".into())).is_none());
        assert!(encode(RegistryKind::Binary, &RegistryValue::Text("abc".into())).is_none()); // odd length
    }

    #[test]
    fn encode_rejects_type_value_mismatch() {
        assert!(encode(RegistryKind::Dword, &RegistryValue::Text("x".into())).is_none());
        assert!(encode(RegistryKind::Sz, &RegistryValue::Int(1)).is_none());
    }

    #[test]
    fn stale_by_hive_key_name_case_insensitive() {
        let prior = vec![
            entry(RegistryKind::Dword, RegistryValue::Int(1)),
            RegistryEntry {
                hive: "HKCU".into(),
                key: r"Software\Y".into(),
                name: "k".into(),
                kind: RegistryKind::Sz,
                value: RegistryValue::Text("z".into()),
            },
        ];
        // Same entry as prior[0] but different case in key/name → still "kept".
        let current = vec![RegistryEntry {
            hive: "hkcu".into(),
            key: r"software\x".into(),
            name: "V".into(),
            kind: RegistryKind::Dword,
            value: RegistryValue::Int(99),
        }];
        let s = stale(&prior, &current);
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].key, r"Software\Y");
    }
}
