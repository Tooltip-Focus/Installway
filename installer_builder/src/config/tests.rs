// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Gaëtan Dezeiraud, Louis Pinaud

use super::*;
use common::model::file_assoc::FileAssoc;
use common::model::plugin_phase::PluginPhase;
use common::model::registry_kind::RegistryKind;
use common::model::registry_value::RegistryValue;

/// A CLI whose only argument is `--config <cfg>`.
fn cli_with_config(cfg: PathBuf) -> PackOptions {
    PackOptions {
        config: Some(cfg),
        ..PackOptions::default()
    }
}

const SAMPLE: &str = "\
product = 'myapp'
product_id = 'myapp'
publisher = 'Acme'
hintway_tenant_id = 'tenant-123'
to_version = '1.0'
input = 'build/myapp'
exe = 'myapp.exe'
priv_key = 'keys/priv.key'
out = 'dist/setup.exe'
assoc = ['.myx:Doc']
force_reinstall = true
pak_workers = 4
";

fn write_cfg(body: &str) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("pack.toml");
    std::fs::write(&p, body).unwrap();
    (dir, p)
}

/// TOML fills everything; resolve succeeds with file values.
#[test]
fn resolves_from_file() {
    let (_dir, cfg) = write_cfg(SAMPLE);
    let r = PackArgs::resolve(cli_with_config(cfg)).unwrap();
    assert_eq!(r.product, "myapp");
    assert_eq!(r.product_id, "myapp");
    assert_eq!(r.publisher, "Acme");
    assert_eq!(r.opts.hintway_tenant_id.as_deref(), Some("tenant-123"));
    assert_eq!(r.assoc, vec![AssocEntry::Short(".myx:Doc".to_string())]);
    assert!(r.opts.force_reinstall); // from file
    assert_eq!(r.opts.pak_workers, std::num::NonZeroU32::new(4));
}

/// CLI value wins over the file value.
#[test]
fn cli_overrides_file() {
    let (_dir, cfg) = write_cfg(SAMPLE);
    let mut cli = cli_with_config(cfg);
    cli.product = Some("override".to_string());
    cli.assoc = vec![".zzz:Other".into()];
    let r = PackArgs::resolve(cli).unwrap();
    assert_eq!(r.product, "override"); // CLI over file
    assert_eq!(r.assoc, vec![AssocEntry::Short(".zzz:Other".to_string())]); // CLI list replaces file list
    assert_eq!(r.publisher, "Acme"); // untouched, from file
}

/// Missing a required field (no CLI, no file) errors naming the field.
#[test]
fn missing_required_errors() {
    let cli = PackOptions {
        priv_key_literal: Some("aa".repeat(32)), // satisfy key check so product fires
        ..PackOptions::default()
    };
    let err = PackArgs::resolve(cli).unwrap_err().to_string();
    assert!(err.contains("product"), "got: {err}");
}

#[test]
fn product_id_validation() {
    for ok in ["MyApp", "Acme.App", "a-b_c", "App2", "x"] {
        assert!(validate_product_id(ok).is_ok(), "should accept {ok}");
    }
    for bad in [
        "",              // empty
        "1abc",          // starts with digit
        "_app",          // starts with non-letter
        "my app",        // space
        "a/b",           // slash
        "app:1",         // colon
        "café",          // non-ASCII
        &"a".repeat(51), // too long
    ] {
        assert!(validate_product_id(bad).is_err(), "should reject {bad:?}");
    }
}

#[test]
fn parse_assocs_valid_and_colon_in_desc() {
    let v = parse_assocs(&short(&[".myx:My Doc", ".a:b:c"])).unwrap();
    assert_eq!(v[0].ext, ".myx");
    assert_eq!(v[0].description, "My Doc");
    // split_once on the first ':' -> description keeps the rest.
    assert_eq!(v[1].ext, ".a");
    assert_eq!(v[1].description, "b:c");
}

#[test]
fn parse_assocs_rejects_bad() {
    assert!(parse_assocs(&short(&["noColon"])).is_err());
    assert!(parse_assocs(&short(&[":nodesc"])).is_err()); // empty ext
}

fn short(v: &[&str]) -> Vec<AssocEntry> {
    v.iter().map(|s| AssocEntry::Short(s.to_string())).collect()
}

// SAMPLE without its `assoc` line: TOML forbids it next to `[[assoc]]`.
fn resolve_assoc(extra: &str) -> Result<Vec<FileAssoc>> {
    let (_dir, cfg) = write_cfg(&format!(
        "{}{extra}",
        SAMPLE.replace("assoc = ['.myx:Doc']\n", "")
    ));
    let r = PackArgs::resolve(cli_with_config(cfg))?;
    parse_assocs(&r.assoc)
}

#[test]
fn assoc_tables_parse_icon() {
    let v = resolve_assoc(
        "\n[[assoc]]\next='MYX'\ndescription=' My Doc '\n\
             [[assoc]]\next='.a'\ndescription='A'\nicon='res\\doc.dll'\nicon_index=2\n\
             [[assoc]]\next='.b'\ndescription='B'\nicon_id=101\n",
    )
    .unwrap();
    assert_eq!(v[0].ext, ".myx");
    assert_eq!(v[0].description, "My Doc");
    assert_eq!(v[0].icon, "");
    assert_eq!(v[0].icon_index, 0);
    assert_eq!(v[1].icon, r"res\doc.dll");
    assert_eq!(v[1].icon_index, 2);
    assert_eq!(v[2].icon_index, -101);
}

#[test]
fn assoc_strings_and_tables_mix() {
    let v = resolve_assoc(
        "assoc = ['.old:Old', { ext = '.new', description = 'New', icon_index = 1 }]\n",
    )
    .unwrap();
    assert_eq!(v[0].ext, ".old");
    assert_eq!(v[0].icon_index, 0);
    assert_eq!(v[1].ext, ".new");
    assert_eq!(v[1].icon_index, 1);
}

#[test]
fn assoc_tables_reject_bad() {
    let t = |body: &str| resolve_assoc(&format!("\n[[assoc]]\n{body}\n"));
    assert!(t("ext='.a'\ndescription='A'\nicon_index=1\nicon_id=5").is_err());
    assert!(t("ext='.a'\ndescription='A'\nicon_index=-1").is_err());
    assert!(t("ext='.a'\ndescription='A'\nicon_id=0").is_err());
    assert!(t("ext='.a'\ndescription='A'\nicon_id=4294967295").is_err());
    assert!(t("ext=''\ndescription='A'").is_err());
    let err = t("ext='.a'\ndescription='A'\nicon_idx=1").unwrap_err();
    assert!(format!("{err:#}").contains("icon_idx"), "got: {err:#}");
    assert!(t("ext='.a'").is_err());
    assert!(resolve_assoc("assoc = [1]\n").is_err());
}

/// Unknown keys in the config are rejected (typo guard).
#[test]
fn unknown_key_rejected() {
    let (_dir, cfg) = write_cfg("produdct = 'oops'\n");
    assert!(PackArgs::resolve(cli_with_config(cfg)).is_err());
}

fn resolve_with(extra: &str) -> Result<PackArgs> {
    let (_dir, cfg) = write_cfg(&format!("{SAMPLE}{extra}"));
    PackArgs::resolve(cli_with_config(cfg))
}

#[test]
fn registry_parsed_and_typed() {
    let r = resolve_with(
        "\n[[registry]]\nhive='HKCU'\nkey='Software\\\\X'\nname='Build'\ntype='dword'\nvalue=7\n\
             [[registry]]\nhive='HKCU'\nkey='%APP_KEY%'\ntype='multi_sz'\nvalue=['a','b']\n",
    )
    .unwrap();
    assert_eq!(r.registry.len(), 2);
    assert_eq!(r.registry[0].kind, RegistryKind::Dword);
    assert_eq!(r.registry[0].value, RegistryValue::Int(7));
    assert_eq!(r.registry[1].kind, RegistryKind::MultiSz);
    assert_eq!(
        r.registry[1].value,
        RegistryValue::List(vec!["a".into(), "b".into()])
    );
}

#[test]
fn registry_rejects_bad_inputs() {
    // unknown type
    assert!(resolve_with("\n[[registry]]\nhive='HKCU'\nkey='K'\ntype='nope'\nvalue=1\n").is_err());
    // unknown hive (only HKCU / HKLM allowed)
    assert!(resolve_with("\n[[registry]]\nhive='HKXX'\nkey='K'\ntype='sz'\nvalue='x'\n").is_err());
    // dword given a string
    assert!(
        resolve_with("\n[[registry]]\nhive='HKCU'\nkey='K'\ntype='dword'\nvalue='x'\n").is_err()
    );
    // bad hex for binary
    assert!(
        resolve_with("\n[[registry]]\nhive='HKCU'\nkey='K'\ntype='binary'\nvalue='XY'\n").is_err()
    );
    // empty key
    assert!(resolve_with("\n[[registry]]\nhive='HKCU'\nkey=''\ntype='sz'\nvalue='x'\n").is_err());
    // key starting with '\'
    assert!(
        resolve_with("\n[[registry]]\nhive='HKCU'\nkey='\\X'\ntype='sz'\nvalue='x'\n").is_err()
    );
}

#[test]
fn registry_accepts_hklm() {
    let r = resolve_with("\n[[registry]]\nhive='hklm'\nkey='Software\\X'\ntype='sz'\nvalue='y'\n")
        .unwrap();
    assert_eq!(r.registry[0].hive, "HKLM");
}

#[test]
fn plugins_parsed_and_validated() {
    let r = resolve_with(
        "\n[[plugin]]\nname='do-x'\ndll='plugins/x.dll'\nphase='pre-install'\n\
             [[plugin]]\nname='do_y'\ndll='plugins/y.dll'\nphase='post_install'\nrequired=false\n\
             [[plugin]]\nname='ask'\ndll='plugins/ask.dll'\nphase='pre-install'\nui=true\n",
    )
    .unwrap();
    assert_eq!(r.plugins.len(), 3);
    assert_eq!(r.plugins[0].name, "do-x");
    assert_eq!(r.plugins[0].phase, PluginPhase::PreInstall);
    assert!(r.plugins[0].required);
    assert!(!r.plugins[0].ui); // defaults false
    assert_eq!(r.plugins[1].phase, PluginPhase::PostInstall);
    assert!(!r.plugins[1].required);
    assert!(r.plugins[2].ui); // opt-in parsed
}

#[test]
fn plugins_reject_bad() {
    // unknown phase
    assert!(resolve_with("\n[[plugin]]\nname='a'\ndll='a.dll'\nphase='nope'\n").is_err());
    // illegal name
    assert!(resolve_with("\n[[plugin]]\nname='a b'\ndll='a.dll'\nphase='pre-install'\n").is_err());
    // duplicate (case-insensitive)
    assert!(
        resolve_with(
            "\n[[plugin]]\nname='a'\ndll='a.dll'\nphase='pre-install'\n\
                 [[plugin]]\nname='A'\ndll='b.dll'\nphase='pre-install'\n"
        )
        .is_err()
    );
}

#[test]
fn features_parsed_and_validated() {
    let r = resolve_with(
        "\n[[feature]]\nid='D1'\npaths=['Dossier1']\ndefault=true\n\
             [[feature]]\nid='D2'\npaths=['data/**','extra/*.bin']\n",
    )
    .unwrap();
    assert_eq!(r.features.len(), 2);
    assert_eq!(r.features[0].id, "D1");
    assert_eq!(r.features[0].paths, vec!["Dossier1".to_string()]);
    assert!(r.features[0].default_enabled); // default=true parsed
    assert_eq!(r.features[1].paths.len(), 2);
    assert!(!r.features[1].default_enabled); // omitted → false
}

#[test]
fn features_reject_bad() {
    // empty id
    assert!(resolve_with("\n[[feature]]\nid=''\npaths=['x']\n").is_err());
    // illegal id char
    assert!(resolve_with("\n[[feature]]\nid='a b'\npaths=['x']\n").is_err());
    // duplicate (case-insensitive)
    assert!(
        resolve_with("\n[[feature]]\nid='a'\npaths=['x']\n[[feature]]\nid='A'\npaths=['y']\n")
            .is_err()
    );
    // no paths
    assert!(resolve_with("\n[[feature]]\nid='a'\npaths=[]\n").is_err());
    // unknown field
    assert!(resolve_with("\n[[feature]]\nid='a'\npaths=['x']\nnope=1\n").is_err());
}

#[test]
fn shortcuts_parsed_and_validated() {
    let r = resolve_with(
            "\n[[shortcut]]\ndir='%DESKTOP%'\nname='My App'\ntarget='%EXE%'\n\
             [[shortcut]]\ndir='%INSTALL_DIR%'\nname='Tools'\ntarget='bin/tool.exe'\nargs='--fast'\n",
        )
        .unwrap();
    assert_eq!(r.shortcuts.len(), 2);
    assert_eq!(r.shortcuts[0].dir, "%DESKTOP%");
    assert_eq!(r.shortcuts[0].name, "My App");
    assert_eq!(r.shortcuts[0].target, "%EXE%");
    assert_eq!(r.shortcuts[0].args, "");
    assert_eq!(r.shortcuts[1].args, "--fast");
}

#[test]
fn shortcuts_reject_bad() {
    // empty name
    assert!(resolve_with("\n[[shortcut]]\ndir='%DESKTOP%'\nname=''\ntarget='a.exe'\n").is_err());
    // empty target
    assert!(resolve_with("\n[[shortcut]]\ndir='%DESKTOP%'\nname='X'\ntarget=''\n").is_err());
    // empty dir
    assert!(resolve_with("\n[[shortcut]]\ndir=''\nname='X'\ntarget='a.exe'\n").is_err());
    // path separator in name
    assert!(
        resolve_with("\n[[shortcut]]\ndir='%DESKTOP%'\nname='a\\\\b'\ntarget='a.exe'\n").is_err()
    );
    // unknown field
    assert!(
        resolve_with("\n[[shortcut]]\ndir='%DESKTOP%'\nname='X'\ntarget='a.exe'\nicon='x'\n")
            .is_err()
    );
}

#[test]
fn shortcut_feature_valid_and_canonicalized() {
    // The shortcut references the declared feature case-insensitively; it is
    // canonicalized to the declared id so it matches runtime active_features.
    let r = resolve_with(
        "\n[[feature]]\nid='Pro'\npaths=['pro/**']\n\
             [[shortcut]]\ndir='%DESKTOP%'\nname='Pro Tool'\ntarget='%EXE%'\nfeature='pro'\n\
             [[shortcut]]\ndir='%DESKTOP%'\nname='Base'\ntarget='%EXE%'\n",
    )
    .unwrap();
    assert_eq!(r.shortcuts[0].feature, "Pro"); // canonicalized casing
    assert_eq!(r.shortcuts[1].feature, ""); // no feature → unconditional
}

#[test]
fn shortcut_rejects_unknown_feature() {
    // A feature that no [[feature]] declares is a build-time error.
    assert!(
        resolve_with(
            "\n[[shortcut]]\ndir='%DESKTOP%'\nname='X'\ntarget='a.exe'\nfeature='ghost'\n"
        )
        .is_err()
    );
    // Even with other features declared, an unmatched id still fails.
    assert!(
        resolve_with(
            "\n[[feature]]\nid='Pro'\npaths=['pro/**']\n\
                 [[shortcut]]\ndir='%DESKTOP%'\nname='X'\ntarget='a.exe'\nfeature='other'\n"
        )
        .is_err()
    );
}

#[test]
fn install_dir_restriction_defaults_and_parses() {
    // Absent → Enforce.
    assert_eq!(
        resolve_with("").unwrap().install_dir_restriction,
        InstallDirRestriction::Enforce
    );
    // From file, accepting `-`/`_` and case variations.
    assert_eq!(
        resolve_with("\ninstall_dir_restriction = 'default_dir_only'\n")
            .unwrap()
            .install_dir_restriction,
        InstallDirRestriction::DefaultDirOnly
    );
    assert_eq!(
        resolve_with("\ninstall_dir_restriction = 'BYPASS'\n")
            .unwrap()
            .install_dir_restriction,
        InstallDirRestriction::Bypass
    );
    // Unknown value errors.
    assert!(resolve_with("\ninstall_dir_restriction = 'nope'\n").is_err());
}

#[test]
fn uninstall_dir_policy_defaults_and_parses() {
    // Absent → Purge.
    assert_eq!(
        resolve_with("").unwrap().uninstall_dir_policy,
        UninstallDirPolicy::Purge
    );
    // From file, case-insensitive.
    assert_eq!(
        resolve_with("\nuninstall_dir_policy = 'TRACKED'\n")
            .unwrap()
            .uninstall_dir_policy,
        UninstallDirPolicy::Tracked
    );
    // Unknown value errors.
    assert!(resolve_with("\nuninstall_dir_policy = 'nope'\n").is_err());
}

#[test]
fn feature_mode_defaults_and_parses() {
    // Absent → Sticky (backward-compatible inherit-on-upgrade).
    assert_eq!(resolve_with("").unwrap().feature_mode, FeatureMode::Sticky);
    // From file, case-insensitive.
    assert_eq!(
        resolve_with("\nfeature_mode = 'override'\n")
            .unwrap()
            .feature_mode,
        FeatureMode::Override
    );
    assert_eq!(
        resolve_with("\nfeature_mode = 'STICKY'\n")
            .unwrap()
            .feature_mode,
        FeatureMode::Sticky
    );
    // Unknown value errors.
    assert!(resolve_with("\nfeature_mode = 'nope'\n").is_err());
}

#[test]
fn choice_words_ignore_case_spaces_and_separator() {
    assert_eq!(
        parse_choice::<InstallDirRestriction>("", Some(" Default_Dir_Only ".into())).unwrap(),
        InstallDirRestriction::DefaultDirOnly
    );
    assert_eq!(
        parse_choice::<LaunchOption>("launch-option", Some("Nope".into()))
            .unwrap_err()
            .to_string(),
        "unknown launch-option 'nope' (checked | unchecked | hidden)"
    );
    let err = resolve_with("\n[[plugin]]\nname='a'\ndll='a.dll'\nphase='nope'\n").unwrap_err();
    assert_eq!(
        format!("{err:#}"),
        "plugin #1 ('a'): unknown phase 'nope' (pre-install | post-install)"
    );
}

#[test]
fn allow_force_path_window_state_defaults_off_and_merges() {
    assert!(!resolve_with("").unwrap().opts.allow_force_path_window_state);
    assert!(
        resolve_with("\nallow_force_path_window_state = true\n")
            .unwrap()
            .opts
            .allow_force_path_window_state
    );
    let (_dir, cfg) = write_cfg(SAMPLE);
    let mut cli = cli_with_config(cfg);
    cli.allow_force_path_window_state = true;
    assert!(
        PackArgs::resolve(cli)
            .unwrap()
            .opts
            .allow_force_path_window_state
    );
}

#[test]
fn launch_option_defaults_and_parses() {
    // Absent → Checked.
    assert_eq!(
        resolve_with("").unwrap().launch_option,
        LaunchOption::Checked
    );
    // From file, case-insensitive.
    assert_eq!(
        resolve_with("\nlaunch_option = 'Unchecked'\n")
            .unwrap()
            .launch_option,
        LaunchOption::Unchecked
    );
    assert_eq!(
        resolve_with("\nlaunch_option = 'hidden'\n")
            .unwrap()
            .launch_option,
        LaunchOption::Hidden
    );
    // Unknown value errors.
    assert!(resolve_with("\nlaunch_option = 'nope'\n").is_err());
}

#[test]
fn licenses_merge_file_and_cli() {
    let (_dir, cfg) = write_cfg(&format!(
        "{SAMPLE}licenses = {{ FR = 'fr.txt', de = 'de.txt' }}\n"
    ));
    let mut cli = cli_with_config(cfg);
    cli.license_lang = vec!["de=cli-de.txt".into(), "ja=ja.txt".into()];
    assert_eq!(
        PackArgs::resolve(cli).unwrap().licenses,
        BTreeMap::from([
            ("de".into(), "cli-de.txt".into()),
            ("fr".into(), "fr.txt".into()),
            ("ja".into(), "ja.txt".into()),
        ])
    );

    // Unknown language, missing '=': both rejected.
    for bad in ["xx=a.txt", "fr"] {
        assert!(
            build_licenses(BTreeMap::new(), [bad.into()]).is_err(),
            "{bad}"
        );
    }
}

// SAMPLE without a priv_key line — used to test the literal-key path.
const SAMPLE_NO_KEY: &str = "\
product = 'myapp'
product_id = 'myapp'
publisher = 'Acme'
to_version = '1.0'
input = 'build/myapp'
exe = 'myapp.exe'
out = 'dist/setup.exe'
";

#[test]
fn priv_key_literal_via_cli() {
    let (_dir, cfg) = write_cfg(SAMPLE_NO_KEY);
    let mut cli = cli_with_config(cfg);
    cli.priv_key_literal = Some("ff".repeat(32));
    let r = PackArgs::resolve(cli).unwrap();
    assert!(r.opts.priv_key.is_none());
    assert_eq!(r.opts.priv_key_literal, Some("ff".repeat(32)));
}

#[test]
fn priv_key_literal_via_file() {
    let hex = "aa".repeat(32);
    let (_dir, cfg) = write_cfg(&format!("{SAMPLE_NO_KEY}\npriv_key_literal = '{hex}'\n"));
    let r = PackArgs::resolve(cli_with_config(cfg)).unwrap();
    assert!(r.opts.priv_key.is_none());
    assert_eq!(r.opts.priv_key_literal, Some(hex));
}

#[test]
fn missing_priv_key_errors() {
    let (_dir, cfg) = write_cfg(SAMPLE_NO_KEY);
    let err = PackArgs::resolve(cli_with_config(cfg))
        .unwrap_err()
        .to_string();
    assert!(err.contains("private key"), "got: {err}");
}

#[test]
fn pub_key_literal_via_cli() {
    let (_dir, cfg) = write_cfg(SAMPLE_NO_KEY);
    let mut cli = cli_with_config(cfg);
    cli.priv_key_literal = Some("aa".repeat(32));
    cli.pub_key_literal = Some("bb".repeat(32));
    let r = PackArgs::resolve(cli).unwrap();
    assert!(r.opts.pub_key.is_none());
    assert_eq!(r.opts.pub_key_literal, Some("bb".repeat(32)));
}

#[test]
fn pub_key_literal_via_file() {
    let hex = "cc".repeat(32);
    let (_dir, cfg) = write_cfg(&format!(
        "{SAMPLE_NO_KEY}\npriv_key_literal = '{}'\npub_key_literal = '{hex}'\n",
        "aa".repeat(32)
    ));
    let r = PackArgs::resolve(cli_with_config(cfg)).unwrap();
    assert!(r.opts.pub_key.is_none());
    assert_eq!(r.opts.pub_key_literal, Some(hex));
}
