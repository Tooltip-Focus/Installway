// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Gaëtan Dezeiraud, Louis Pinaud

use crate::extract::InstallCtx;
use anyhow::{Context, Result};
use common::model::file_assoc::FileAssoc;
use common::model::install_info::InstallInfo;
use common::model::installer_payload::InstallerPayload;
use common::model::manifest::Manifest;
use common::model::plugin_phase::PluginPhase;
use common::model::registry_entry::RegistryEntry;
use common::model::registry_value::RegistryValue;
use common::model::shortcut_entry::ShortcutEntry;
use common::paths::{path_components, same_path};
use common::utils::{days_to_ymd, wide};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, Default)]
pub struct ShortcutOptions {
    pub ignore_desktop: bool,
    pub ignore_start_menu: bool,
}

impl ShortcutOptions {
    fn skips(&self, dir: &str) -> bool {
        (self.ignore_desktop && dir.contains("DESKTOP%"))
            || (self.ignore_start_menu && dir.contains("START_MENU%"))
    }
}

static SHORTCUT_OPTIONS: OnceLock<ShortcutOptions> = OnceLock::new();

/// Record the process-wide shortcut options parsed from the launch arguments.
pub fn set_shortcut_options(opts: ShortcutOptions) {
    let _ = SHORTCUT_OPTIONS.set(opts);
}

/// The process-wide shortcut options; both flags off when never set.
pub(crate) fn shortcut_options() -> ShortcutOptions {
    SHORTCUT_OPTIONS.get().copied().unwrap_or_default()
}

/// Context on an error raised by [`finalize`]: the payload was already
/// committed, so the error is never a cancelled or rolled-back install.
#[derive(Debug)]
pub struct FinalizeFailed;

impl std::fmt::Display for FinalizeFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("finalize")
    }
}

/// Install `ctx`: stage and commit the payload, then write the uninstaller and
/// metadata. The per-folder lock is held across both, so a concurrent run
/// cannot interleave. A metadata error carries [`FinalizeFailed`].
pub fn run(ctx: &InstallCtx<'_>, uninstaller_bytes: &[u8]) -> Result<()> {
    #[cfg(feature = "hintway")]
    crate::analytics::stage("extract");
    let installed = crate::extract::install(ctx)?;
    #[cfg(feature = "hintway")]
    crate::analytics::stage("finalize");
    finalize(
        &ctx.install_dir,
        ctx.payload,
        uninstaller_bytes,
        ctx.archive_bytes,
        &ctx.plugin_inputs,
        ctx.requires_admin,
        &installed.created_dirs,
    )
    .context(FinalizeFailed)?;
    #[cfg(feature = "hintway")]
    crate::analytics::stage("done");
    Ok(())
}

/// Write the uninstaller + metadata to a data folder outside the app directory
/// and register the product in Add/Remove Programs.
///
/// When `requires_admin` is true the data folder is `%ProgramData%\<publisher>\
/// Uninstall\<product>` and the ARP entry goes under `HKLM`; otherwise it is
/// `%LOCALAPPDATA%\..` and `HKCU`. This lets any user see and run the
/// uninstaller for machine-wide installs, while keeping per-user installs
/// invisible to other accounts.
fn finalize(
    install_dir: &Path,
    payload: &InstallerPayload,
    uninstaller_bytes: &[u8],
    archive_bytes: &[u8],
    plugin_inputs: &common::plugin::InputsByPlugin,
    requires_admin: bool,
    created_dirs: &[PathBuf],
) -> Result<()> {
    let data_dir =
        common::paths::uninstall_dir_for(&payload.publisher, &payload.product_id, requires_admin)
            .unwrap_or_else(|| install_dir.to_path_buf());
    fs::create_dir_all(&data_dir)
        .with_context(|| format!("create uninstall data dir {}", data_dir.display()))?;

    // Prior install record, read BEFORE we overwrite installer_info.json, so we
    // can drop the associations / registry entries this version no longer
    // declares (otherwise they orphan and even survive uninstall).
    let prior = InstallInfo::read(&data_dir).ok();
    let prior_assocs: Vec<FileAssoc> = prior
        .as_ref()
        .map(|i| i.associations.clone())
        .unwrap_or_default();
    // Prior shortcut set for reconciliation (the `.lnk`s this version may need
    // to drop). Resolved paths from the previous install record.
    let prior_shortcuts: Vec<ShortcutEntry> = prior
        .as_ref()
        .map(|i| i.shortcuts.clone())
        .unwrap_or_default();
    let created_dirs = merge_created_dirs(prior.as_ref(), install_dir, created_dirs);
    let prior_reg = prior.map(|i| i.registry).unwrap_or_default();

    // Resolve the registry token templates against this install.
    let registry = expand_registry(payload, install_dir);
    // Resolve shortcut templates to absolute dir/target/args, honoring the
    // launch-argument opt-outs (desktop / start-menu).
    let shortcuts = expand_shortcuts(payload, install_dir, requires_admin, shortcut_options());

    // Atomic + retrying write: a fresh `.exe` is the prime Defender trigger
    // (it locks the new file to scan it), so a bare write could fail the
    // install after every product file is already in place.
    let uninstaller_path = data_dir.join("uninstall.exe");
    if let Err(e) = common::utils::write_atomic(&uninstaller_path, uninstaller_bytes) {
        // The retry budget in write_atomic covers transient AV locks. If it is
        // still failing here the uninstaller itself may be running (edge case:
        // user triggered uninstall then immediately re-ran the installer). Kill
        // it and retry once.
        common::log::warn(format!(
            "uninstaller write failed ({e:#}); checking for a running instance"
        ));
        if crate::proc::kill_if_running(&uninstaller_path) {
            common::log::info("terminated running uninstaller; retrying write");
            thread::sleep(Duration::from_millis(500));
            common::utils::write_atomic(&uninstaller_path, uninstaller_bytes)
                .with_context(|| format!("write {}", uninstaller_path.display()))?;
        } else {
            return Err(e).with_context(|| format!("write {}", uninstaller_path.display()));
        }
    }

    // Uninstall subkey = product_id (validated registry-safe at build time).
    let key = payload.product_id.clone();
    let info = InstallInfo {
        product: payload.product.clone(),
        product_id: payload.product_id.clone(),
        publisher: payload.publisher.clone(),
        hintway_tenant_id: payload.hintway_tenant_id.clone(),
        version: payload.to_version.clone(),
        install_dir: install_dir.to_string_lossy().into_owned(),
        installed_at_unix: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or_default(),
        registry_key: key.clone(),
        exe: payload.manifest.exe.clone(),
        associations: payload.associations.clone(),
        shortcuts: shortcuts.clone(),
        registry: registry.clone(),
        plugins: payload.plugins.clone(),
        show_uninstall_complete: payload.show_uninstall_complete,
        requires_admin,
        features: payload.active_features.clone(),
        uninstall_dir_policy: payload.uninstall_dir_policy,
        created_dirs,
    };

    // Extract the plugin DLLs into the data dir so the uninstaller (and the
    // post-install phase below) can run them.
    write_plugin_dlls(&data_dir, payload, archive_bytes)?;

    // Register the Add/Remove Programs entry. Uses the in-memory `info`, not
    // the json file, so the json can safely be written last.
    register_uninstall(
        &info,
        &uninstaller_path,
        requires_admin,
        payload.manifest.full_size,
    )?;

    // Registry / shortcut side effects, performed BEFORE the state files are
    // written. Reconcile associations: drop any the previous install
    // registered that this version no longer declares (so a changed list never
    // orphans ProgIDs / extension handlers), then (re)register the current set.
    // Runs unconditionally (even if the new set is empty or there's no exe).
    let stale = common::assoc::stale(&prior_assocs, &payload.associations);
    if !stale.is_empty() {
        common::assoc::unregister(&payload.product_id, &stale, requires_admin);
    }

    if let Some(exe_name) = &payload.manifest.exe
        && !exe_name.is_empty()
        && !payload.associations.is_empty()
    {
        // ProgIDs are keyed by product_id. Normalize separators so the registry
        // command reads cleanly.
        let exe_str = install_dir
            .join(exe_name)
            .to_string_lossy()
            .replace('/', "\\");
        common::assoc::register(
            &payload.product_id,
            &exe_str,
            &expand_assocs(payload, install_dir),
            requires_admin,
        );
    }

    // Shortcuts: config-driven. Drop `.lnk` files the previous install created
    // that this version no longer declares, then (re)create the current set, so
    // a changed list never orphans a shortcut.
    for e in common::shortcuts::stale(&prior_shortcuts, &shortcuts) {
        remove_shortcut(&e);
    }
    for e in &shortcuts {
        create_shortcut(install_dir, e);
    }

    // Free-form registry: drop entries the previous install wrote but this
    // version no longer declares, then (re)write the current set.
    for e in common::registry::stale(&prior_reg, &registry) {
        common::registry::remove_if_ours(&e);
    }
    for e in &registry {
        common::registry::write(e);
    }

    // State files written LAST. `installer_info.json` is the durable completion
    // marker: until it is (re)written it still holds the PREVIOUS association
    // set, so a crash anywhere above leaves a re-run able to recompute the stale
    // set correctly and self-heal. Atomic writes: a half-written file would
    // break uninstall / version checks.
    common::utils::write_atomic(
        &data_dir.join(Manifest::FILE),
        serde_json::to_string_pretty(&payload.manifest)?.as_bytes(),
    )?;
    common::utils::write_atomic(
        &data_dir.join("version.json"),
        serde_json::to_string_pretty(&serde_json::json!({ "version": payload.to_version }))?
            .as_bytes(),
    )?;
    common::utils::write_atomic(
        &data_dir.join(InstallInfo::FILE),
        serde_json::to_string_pretty(&info)?.as_bytes(),
    )?;
    // Post-install plugins run last, from the data dir, with everything in
    // place and recorded. A failure here must not read as a failed install:
    // every file and registration above is already committed.
    run_post_install_plugins(
        &data_dir,
        payload,
        install_dir,
        plugin_inputs,
        requires_admin,
    )
    .context("post-install step failed (the application itself was installed and registered)")?;

    // Copy the live %TEMP% log next to the uninstaller for support.
    if let Some(src) = common::log::current_path() {
        let _ = fs::copy(&src, data_dir.join("install.log"));
    }

    Ok(())
}

/// The directories to record as created by the installer: this run's, plus
/// those an earlier install into the same folder recorded, since an upgrade
/// finds them on disk and would otherwise lose track of them.
fn merge_created_dirs(
    prior: Option<&InstallInfo>,
    install_dir: &Path,
    created_now: &[PathBuf],
) -> Vec<String> {
    let key = |p: &str| path_components(Path::new(p));
    let mut dirs: Vec<String> = prior
        .filter(|i| same_path(Path::new(&i.install_dir), install_dir))
        .map(|i| i.created_dirs.clone())
        .unwrap_or_default();
    dirs.extend(created_now.iter().map(|d| d.to_string_lossy().into_owned()));
    dirs.sort_by_cached_key(|d| key(d));
    dirs.dedup_by_key(|d| key(d));
    dirs
}

/// Extract every plugin DLL from the payload archive into `<data_dir>/plugins/`.
fn write_plugin_dlls(
    data_dir: &Path,
    payload: &InstallerPayload,
    archive_bytes: &[u8],
) -> Result<()> {
    if payload.plugins.is_empty() {
        return Ok(());
    }
    let archive = crate::archive::PayloadArchive::open(archive_bytes)?;
    for p in &payload.plugins {
        let buf = archive.read_entry(&p.file)?;
        // `p.file` is `plugins/<name>.dll`, relative to the data dir.
        common::utils::write_atomic(&data_dir.join(&p.file), &buf)?;
    }
    Ok(())
}

/// Run the post-install plugins (from the data dir) in isolated child processes.
fn run_post_install_plugins(
    data_dir: &Path,
    payload: &InstallerPayload,
    install_dir: &Path,
    plugin_inputs: &common::plugin::InputsByPlugin,
    requires_admin: bool,
) -> Result<()> {
    let mut items = Vec::new();
    for p in payload
        .plugins
        .iter()
        .filter(|p| p.phase == PluginPhase::PostInstall)
    {
        let inputs_json = common::plugin::inputs_json_for(plugin_inputs, &p.name);
        items.push((p.clone(), data_dir.join(&p.file), inputs_json));
    }
    if items.is_empty() {
        return Ok(());
    }
    let pctx =
        common::model::plugin_ctx::PluginContext::for_install(payload, install_dir, requires_admin);
    let self_exe = std::env::current_exe()?;
    common::plugin::run_each(&self_exe, &pctx, &items, "up", true)
}

/// Precomputed install-context values for the `%TOKEN%` templates shared by
/// registry + shortcut expansion. `publisher` is sanitized so it stays a single
/// path/registry-key component; `install`/`exe` use backslash separators.
struct Tokens {
    install: String,
    exe: String,
    version: String,
    product: String,
    product_id: String,
    publisher: String,
}

impl Tokens {
    fn new(payload: &InstallerPayload, install_dir: &Path) -> Self {
        Tokens {
            install: install_dir.to_string_lossy().replace('/', "\\"),
            exe: install_dir
                .join(payload.manifest.exe.as_deref().unwrap_or(""))
                .to_string_lossy()
                .replace('/', "\\"),
            version: payload.to_version.clone(),
            product: payload.product.clone(),
            product_id: payload.product_id.clone(),
            publisher: common::paths::sanitize_component(&payload.publisher),
        }
    }

    /// Replace the tokens common to every expansion site. Each caller layers its
    /// own extra tokens (`%APP_KEY%`, `%DESKTOP%`, ...) on top of this.
    fn base(&self, s: &str) -> String {
        s.replace("%INSTALL_DIR%", &self.install)
            .replace("%EXE%", &self.exe)
            .replace("%VERSION%", &self.version)
            .replace("%PRODUCT_ID%", &self.product_id)
            .replace("%PRODUCT%", &self.product)
            .replace("%PUBLISHER%", &self.publisher)
    }
}

/// Resolve token templates in each registry entry against this install. Tokens:
/// the shared set (see [`Tokens`]) plus `%APP_KEY%`
/// (= `Software\<publisher>\<product_id>`).
fn expand_registry(payload: &InstallerPayload, install_dir: &Path) -> Vec<RegistryEntry> {
    let tk = Tokens::new(payload, install_dir);
    let app_key = format!(r"Software\{}\{}", tk.publisher, tk.product_id);
    let sub = |s: &str| tk.base(s).replace("%APP_KEY%", &app_key);
    payload
        .registry
        .iter()
        .map(|e| RegistryEntry {
            hive: e.hive.clone(),
            key: sub(&e.key),
            name: sub(&e.name),
            kind: e.kind,
            value: match &e.value {
                RegistryValue::Text(s) => RegistryValue::Text(sub(s)),
                RegistryValue::List(v) => RegistryValue::List(v.iter().map(|s| sub(s)).collect()),
                RegistryValue::Int(n) => RegistryValue::Int(*n),
            },
        })
        .collect()
}

/// Resolve each association's icon template into an absolute path.
fn expand_assocs(payload: &InstallerPayload, install_dir: &Path) -> Vec<FileAssoc> {
    let tk = Tokens::new(payload, install_dir);
    payload
        .associations
        .iter()
        .map(|a| {
            let icon = common::utils::expand_env(&tk.base(a.icon_template()));
            FileAssoc {
                ext: a.ext.clone(),
                description: a.description.clone(),
                icon: under_install_dir(install_dir, icon),
                icon_index: a.icon_index,
            }
        })
        .collect()
}

fn under_install_dir(install_dir: &Path, path: String) -> String {
    if Path::new(&path).is_absolute() {
        path
    } else {
        install_dir.join(&path).to_string_lossy().replace('/', "\\")
    }
}

/// Resolve each declared shortcut's token templates against this install into an
/// expanded `name` and absolute `dir` / `target` strings (plus `args`). Location tokens:
/// `%DESKTOP%` / `%START_MENU%` resolve to the All-Users location when the install
/// is machine-wide and the per-user one otherwise; `%COMMON_DESKTOP%` /
/// `%COMMON_START_MENU%` force All-Users and `%USER_DESKTOP%` / `%USER_START_MENU%`
/// force per-user. Plus `%INSTALL_DIR%`, `%EXE%`, `%VERSION%`, `%PRODUCT%`,
/// `%PRODUCT_ID%`, `%PUBLISHER%`, then `%VAR%` env vars. A relative `target`
/// resolves against the install dir. A shortcut whose `dir` uses an unavailable
/// location is skipped.
fn expand_shortcuts(
    payload: &InstallerPayload,
    install_dir: &Path,
    machine: bool,
    opts: ShortcutOptions,
) -> Vec<ShortcutEntry> {
    if payload.shortcuts.is_empty() {
        return Vec::new();
    }
    let tk = Tokens::new(payload, install_dir);
    let s_of = |o: Option<std::path::PathBuf>| o.map(|p| p.to_string_lossy().into_owned());
    let user_desktop = s_of(common::shortcuts::desktop_dir());
    let user_start = s_of(common::shortcuts::start_menu_dir());
    let common_desktop = s_of(common::shortcuts::common_desktop_dir());
    let common_start = s_of(common::shortcuts::common_start_menu_dir());
    // `%DESKTOP%` / `%START_MENU%` follow the install scope.
    let desktop = if machine {
        &common_desktop
    } else {
        &user_desktop
    };
    let start = if machine { &common_start } else { &user_start };

    // Leave the token in place when its folder can't be resolved, so the loop
    // below detects it as unavailable and skips that shortcut.
    let pick = |o: &Option<String>, tok: &str| o.clone().unwrap_or_else(|| tok.to_string());

    // Shared tokens + the location tokens (specific before generic), then expand
    // %VAR% env tokens.
    let sub = |s: &str| -> String {
        let r = tk
            .base(s)
            .replace(
                "%COMMON_DESKTOP%",
                &pick(&common_desktop, "%COMMON_DESKTOP%"),
            )
            .replace("%USER_DESKTOP%", &pick(&user_desktop, "%USER_DESKTOP%"))
            .replace(
                "%COMMON_START_MENU%",
                &pick(&common_start, "%COMMON_START_MENU%"),
            )
            .replace("%USER_START_MENU%", &pick(&user_start, "%USER_START_MENU%"))
            .replace("%DESKTOP%", &pick(desktop, "%DESKTOP%"))
            .replace("%START_MENU%", &pick(start, "%START_MENU%"));
        common::utils::expand_env(&r)
    };

    let mut out = Vec::with_capacity(payload.shortcuts.len());
    for s in &payload.shortcuts {
        // Feature condition: a shortcut tied to a feature is created only
        // when that feature is active. An empty `feature` is unconditional.
        if !s.feature.is_empty() && !payload.active_features.iter().any(|f| f == &s.feature) {
            common::log::info(format!(
                "shortcut '{}': feature '{}' inactive - skipped",
                s.name, s.feature
            ));
            continue;
        }
        if opts.skips(&s.dir) {
            common::log::info(format!(
                "shortcut '{}': {} skipped by launch argument",
                s.name, s.dir
            ));
            continue;
        }
        let dir = sub(&s.dir);
        // An unresolved location token means the folder isn't available - skip.
        // Every location token ends in `DESKTOP%` or `START_MENU%`.
        if dir.contains("DESKTOP%") || dir.contains("START_MENU%") {
            common::log::warn(format!(
                "shortcut '{}': location {} unavailable - skipped",
                s.name, s.dir
            ));
            continue;
        }
        out.push(ShortcutEntry {
            dir,
            name: common::paths::sanitize_component(&sub(&s.name)),
            target: under_install_dir(install_dir, sub(&s.target)),
            args: sub(&s.args),
            feature: String::new(),
        });
    }
    out
}

/// Create one resolved shortcut. Best effort: a failed shortcut must not fail
/// the install, but failures are logged so support can tell why one is missing.
fn create_shortcut(install_dir: &Path, e: &ShortcutEntry) {
    let path = common::shortcuts::lnk_path(e);
    if let Some(parent) = path.parent()
        && let Err(err) = fs::create_dir_all(parent)
    {
        common::log::warn(format!(
            "shortcut: could not create folder {}: {err}",
            parent.display()
        ));
        return;
    }
    match mslnk::ShellLink::new(&e.target) {
        Ok(mut lnk) => {
            lnk.set_working_dir(Some(install_dir.to_string_lossy().into_owned()));
            if !e.args.is_empty() {
                lnk.set_arguments(Some(e.args.clone()));
            }
            match lnk.create_lnk(&path) {
                Ok(()) => common::log::info(format!("shortcut created: {}", path.display())),
                Err(err) => common::log::warn(format!(
                    "shortcut: could not write {}: {err}",
                    path.display()
                )),
            }
        }
        Err(err) => common::log::warn(format!(
            "shortcut: could not build link to {}: {err}",
            e.target
        )),
    }
}

/// Remove one shortcut's `.lnk` (upgrade reconciliation). Best effort.
fn remove_shortcut(e: &ShortcutEntry) {
    let path = common::shortcuts::lnk_path(e);
    match fs::remove_file(&path) {
        Ok(()) => common::log::info(format!("shortcut removed (stale): {}", path.display())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => common::log::warn(format!(
            "shortcut: could not remove stale {}: {err}",
            path.display()
        )),
    }
}

fn register_uninstall(
    info: &InstallInfo,
    uninstaller_path: &Path,
    machine: bool,
    install_bytes: u64,
) -> Result<()> {
    use windows::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_WRITE, REG_OPTION_NON_VOLATILE,
        RegCloseKey, RegCreateKeyExW,
    };
    use windows::core::PCWSTR;

    let root = if machine {
        HKEY_LOCAL_MACHINE
    } else {
        HKEY_CURRENT_USER
    };
    let sub = format!(
        r"Software\Microsoft\Windows\CurrentVersion\Uninstall\{}",
        info.registry_key
    );
    let sub_w = wide(&sub);

    unsafe {
        let mut hkey = HKEY::default();
        RegCreateKeyExW(
            root,
            PCWSTR(sub_w.as_ptr()),
            None,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut hkey,
            None,
        )
        .ok()
        .context("RegCreateKeyEx failed")?;

        set_sz_logged(hkey, "DisplayName", &info.product);
        set_sz_logged(hkey, "DisplayVersion", &info.version);
        set_sz_logged(
            hkey,
            "UninstallString",
            &format!("\"{}\"", uninstaller_path.display()),
        );
        set_sz_logged(
            hkey,
            "QuietUninstallString",
            &format!("\"{}\" --silent", uninstaller_path.display()),
        );
        set_sz_logged(hkey, "InstallLocation", &info.install_dir);
        set_sz_logged(hkey, "Publisher", &info.publisher);
        set_sz_logged(
            hkey,
            "InstallDate",
            &install_date_yyyymmdd(info.installed_at_unix),
        );
        // The app's own exe carries the product icon; the uninstaller exe is
        // the fallback when the build declares no exe.
        let icon = if let Some(exe_name) = info
            .exe
            .as_deref()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            Path::new(&info.install_dir)
                .join(exe_name)
                .to_string_lossy()
                .replace('/', "\\")
        } else {
            uninstaller_path.to_string_lossy().into_owned()
        };
        set_sz_logged(hkey, "DisplayIcon", &icon);
        set_sz_logged(hkey, "NoModify", "1");
        set_sz_logged(hkey, "NoRepair", "1");
        let est_kb = (install_bytes / 1024).min(u32::MAX as u64) as u32;
        if est_kb > 0 {
            set_dword_logged(hkey, "EstimatedSize", est_kb);
        }

        let _ = RegCloseKey(hkey);
    }
    Ok(())
}

unsafe fn set_sz(
    hkey: windows::Win32::System::Registry::HKEY,
    name: &str,
    value: &str,
) -> Result<()> {
    use windows::Win32::System::Registry::{REG_SZ, RegSetValueExW};
    use windows::core::PCWSTR;
    let n = wide(name);
    let v = wide(value);
    let bytes: Vec<u8> = v.iter().flat_map(|u| u.to_le_bytes()).collect();
    unsafe { RegSetValueExW(hkey, PCWSTR(n.as_ptr()), None, REG_SZ, Some(&bytes)) }
        .ok()
        .with_context(|| format!("RegSetValueEx({name}) failed"))
}

/// `set_sz`, but logs (instead of silently dropping) a failure to write one
/// Add/Remove Programs field. One missing field shouldn't abort registration -
/// but a support engineer staring at a half-empty entry needs to know why.
fn set_sz_logged(hkey: windows::Win32::System::Registry::HKEY, name: &str, value: &str) {
    if let Err(e) = unsafe { set_sz(hkey, name, value) } {
        common::log::warn(format!("registry: could not set {name}: {e:#}"));
    }
}

fn set_dword_logged(hkey: windows::Win32::System::Registry::HKEY, name: &str, value: u32) {
    use windows::Win32::System::Registry::{REG_DWORD, RegSetValueExW};
    use windows::core::PCWSTR;
    let n = wide(name);
    let r = unsafe {
        RegSetValueExW(
            hkey,
            PCWSTR(n.as_ptr()),
            None,
            REG_DWORD,
            Some(&value.to_le_bytes()),
        )
    };
    if r.is_err() {
        common::log::warn(format!("registry: could not set {name}"));
    }
}

fn install_date_yyyymmdd(unix: i64) -> String {
    // crude UTC date conversion (no chrono dependency).
    let days = unix / 86400;
    let (y, m, d) = days_to_ymd(days);
    format!("{:04}{:02}{:02}", y, m, d)
}

pub fn launch_product(install_dir: &Path, exe: Option<&str>) -> Result<()> {
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    use windows::core::PCWSTR;
    let Some(exe_rel) = exe else {
        return Ok(());
    };
    if exe_rel.trim().is_empty() {
        return Ok(());
    }
    let full = install_dir.join(exe_rel);
    let path_w = wide(&full.to_string_lossy());
    let dir_w = wide(&install_dir.to_string_lossy());
    let op = wide("open");
    unsafe {
        ShellExecuteW(
            None,
            PCWSTR(op.as_ptr()),
            PCWSTR(path_w.as_ptr()),
            PCWSTR::null(),
            PCWSTR(dir_w.as_ptr()),
            SW_SHOWNORMAL,
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use common::model::shortcut_entry::ShortcutEntry;

    /// The wizards tell a metadata failure from a cancelled install by this
    /// marker, and still show the cause after the `finalize` prefix.
    #[test]
    fn finalize_failed_marks_the_error_and_keeps_its_cause() {
        let e = anyhow::anyhow!("write installer_info.json").context(FinalizeFailed);
        assert!(e.is::<FinalizeFailed>());
        assert_eq!(format!("{e:#}"), "finalize: write installer_info.json");
        assert!(!anyhow::anyhow!("cancelled by user").is::<FinalizeFailed>());
    }

    fn payload_with(shortcuts: Vec<ShortcutEntry>) -> InstallerPayload {
        InstallerPayload {
            product: "P".into(),
            to_version: "1.1".into(),
            manifest: Manifest {
                exe: Some("a.exe".into()),
                ..Default::default()
            },
            shortcuts,
            ..Default::default()
        }
    }

    fn prior_info(install_dir: &str, created_dirs: &[&str]) -> InstallInfo {
        InstallInfo {
            install_dir: install_dir.into(),
            created_dirs: created_dirs.iter().map(|d| d.to_string()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn merge_created_dirs_keeps_prior_dirs_of_the_same_folder() {
        let dir = Path::new(r"C:\Apps\MyApp");
        let prior = prior_info(r"c:\apps\myapp\", &[r"C:\Apps\MyApp", r"C:\Apps\MyApp\bin"]);
        let now = [
            PathBuf::from(r"C:\Apps\MyApp\BIN"),
            PathBuf::from(r"C:\Apps\MyApp\new"),
        ];
        assert_eq!(
            merge_created_dirs(Some(&prior), dir, &now),
            vec![r"C:\Apps\MyApp", r"C:\Apps\MyApp\bin", r"C:\Apps\MyApp\new"]
        );
        // A prior install elsewhere says nothing about this folder.
        let elsewhere = prior_info(r"D:\Other", &[r"D:\Other"]);
        assert_eq!(
            merge_created_dirs(Some(&elsewhere), dir, &now[1..]),
            vec![r"C:\Apps\MyApp\new"]
        );
        assert!(merge_created_dirs(None, dir, &[]).is_empty());
    }

    #[test]
    fn expand_resolves_install_dir_exe_and_args_tokens() {
        let dir = Path::new(r"C:\Apps\MyApp");
        let p = payload_with(vec![ShortcutEntry {
            dir: r"%INSTALL_DIR%\sub".into(),
            name: "%PRODUCT% Tool".into(),
            target: "%EXE%".into(),
            args: "--name %PRODUCT% --v %VERSION%".into(),
            feature: String::new(),
        }]);
        let out = expand_shortcuts(&p, dir, false, ShortcutOptions::default());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].dir, r"C:\Apps\MyApp\sub");
        assert_eq!(out[0].name, "P Tool");
        assert_eq!(out[0].target, r"C:\Apps\MyApp\a.exe");
        assert_eq!(out[0].args, "--name P --v 1.1");
    }

    #[test]
    fn expand_assocs_resolves_icon_paths() {
        let dir = Path::new(r"C:\Apps\MyApp");
        let assoc = |icon: &str, icon_index| FileAssoc {
            ext: ".myx".into(),
            description: "Doc".into(),
            icon: icon.into(),
            icon_index,
        };
        let p = InstallerPayload {
            associations: vec![
                assoc("", 0),
                assoc(r"%INSTALL_DIR%\res\doc.ico", 0),
                assoc("res/doc.dll", 2),
                assoc(r"D:\icons\x.dll", -101),
            ],
            ..payload_with(Vec::new())
        };
        let out = expand_assocs(&p, dir);
        let icons: Vec<&str> = out.iter().map(|a| a.icon.as_str()).collect();
        assert_eq!(
            icons,
            [
                r"C:\Apps\MyApp\a.exe",
                r"C:\Apps\MyApp\res\doc.ico",
                r"C:\Apps\MyApp\res\doc.dll",
                r"D:\icons\x.dll",
            ]
        );
        assert_eq!(out[2].icon_index, 2);
        assert_eq!(out[3].icon_index, -101);
        assert_eq!(out[0].ext, ".myx");
    }

    #[test]
    fn expand_joins_relative_target_to_install_dir() {
        let dir = Path::new(r"C:\Apps\MyApp");
        let p = payload_with(vec![ShortcutEntry {
            dir: r"C:\Shortcuts".into(),
            name: "Helper".into(),
            target: "bin/helper.exe".into(),
            args: String::new(),
            feature: String::new(),
        }]);
        let out = expand_shortcuts(&p, dir, false, ShortcutOptions::default());
        assert_eq!(out[0].target, r"C:\Apps\MyApp\bin\helper.exe");
    }

    #[test]
    fn expand_keeps_absolute_target_verbatim() {
        let dir = Path::new(r"C:\Apps\MyApp");
        let p = payload_with(vec![ShortcutEntry {
            dir: r"C:\Shortcuts".into(),
            name: "Notepad".into(),
            target: r"C:\Windows\notepad.exe".into(),
            args: String::new(),
            feature: String::new(),
        }]);
        let out = expand_shortcuts(&p, dir, false, ShortcutOptions::default());
        assert_eq!(out[0].target, r"C:\Windows\notepad.exe");
    }

    #[test]
    fn expand_empty_is_empty() {
        let p = payload_with(Vec::new());
        assert!(
            expand_shortcuts(&p, Path::new(r"C:\x"), false, ShortcutOptions::default()).is_empty()
        );
    }

    #[test]
    fn shortcut_options_skips_by_kind() {
        // Desktop-only ignores every desktop location token, not start-menu ones.
        let d = ShortcutOptions {
            ignore_desktop: true,
            ignore_start_menu: false,
        };
        assert!(d.skips("%DESKTOP%"));
        assert!(d.skips(r"%DESKTOP%\Sub"));
        assert!(d.skips("%COMMON_DESKTOP%"));
        assert!(d.skips("%USER_DESKTOP%"));
        assert!(!d.skips("%START_MENU%"));
        assert!(!d.skips("%INSTALL_DIR%"));

        // Start-menu-only is the mirror image.
        let s = ShortcutOptions {
            ignore_desktop: false,
            ignore_start_menu: true,
        };
        assert!(s.skips("%START_MENU%"));
        assert!(s.skips("%COMMON_START_MENU%"));
        assert!(s.skips("%USER_START_MENU%"));
        assert!(!s.skips("%DESKTOP%"));
        assert!(!s.skips("%INSTALL_DIR%"));

        // Default keeps everything; both-on drops both kinds.
        let none = ShortcutOptions::default();
        assert!(!none.skips("%DESKTOP%"));
        assert!(!none.skips("%START_MENU%"));
        let both = ShortcutOptions {
            ignore_desktop: true,
            ignore_start_menu: true,
        };
        assert!(both.skips("%DESKTOP%"));
        assert!(both.skips("%START_MENU%"));
    }

    #[test]
    fn expand_skips_desktop_when_ignored() {
        let dir = Path::new(r"C:\Apps\MyApp");
        let p = payload_with(vec![
            ShortcutEntry {
                dir: "%DESKTOP%".into(),
                name: "OnDesktop".into(),
                target: "%EXE%".into(),
                args: String::new(),
                feature: String::new(),
            },
            // Install-dir shortcuts always resolve, so they make a deterministic
            // survivor regardless of the test host's Desktop folder.
            ShortcutEntry {
                dir: "%INSTALL_DIR%".into(),
                name: "InDir".into(),
                target: "%EXE%".into(),
                args: String::new(),
                feature: String::new(),
            },
        ]);
        let opts = ShortcutOptions {
            ignore_desktop: true,
            ignore_start_menu: false,
        };
        let out = expand_shortcuts(&p, dir, false, opts);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].name, "InDir");
    }

    #[test]
    fn expand_skips_start_menu_when_ignored() {
        let dir = Path::new(r"C:\Apps\MyApp");
        let p = payload_with(vec![
            ShortcutEntry {
                dir: r"%START_MENU%\Group".into(),
                name: "InStartMenu".into(),
                target: "%EXE%".into(),
                args: String::new(),
                feature: String::new(),
            },
            ShortcutEntry {
                dir: "%INSTALL_DIR%".into(),
                name: "InDir".into(),
                target: "%EXE%".into(),
                args: String::new(),
                feature: String::new(),
            },
        ]);
        let opts = ShortcutOptions {
            ignore_desktop: false,
            ignore_start_menu: true,
        };
        let out = expand_shortcuts(&p, dir, false, opts);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].name, "InDir");
    }

    #[test]
    fn expand_default_keeps_install_dir_shortcut() {
        // Neither flag set: an install-dir shortcut is untouched.
        let dir = Path::new(r"C:\Apps\MyApp");
        let p = payload_with(vec![ShortcutEntry {
            dir: "%INSTALL_DIR%".into(),
            name: "InDir".into(),
            target: "%EXE%".into(),
            args: String::new(),
            feature: String::new(),
        }]);
        let out = expand_shortcuts(&p, dir, false, ShortcutOptions::default());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].name, "InDir");
    }

    #[test]
    fn expand_creates_feature_shortcut_only_when_active() {
        let dir = Path::new(r"C:\Apps\MyApp");
        // %INSTALL_DIR% always resolves, so presence is deterministic.
        let mut p = payload_with(vec![
            ShortcutEntry {
                dir: "%INSTALL_DIR%".into(),
                name: "ProTool".into(),
                target: "%EXE%".into(),
                args: String::new(),
                feature: "Pro".into(),
            },
            ShortcutEntry {
                dir: "%INSTALL_DIR%".into(),
                name: "Base".into(),
                target: "%EXE%".into(),
                args: String::new(),
                feature: String::new(),
            },
        ]);

        // Feature inactive: only the unconditional shortcut survives.
        p.active_features = vec![];
        let out = expand_shortcuts(&p, dir, false, ShortcutOptions::default());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].name, "Base");

        // Feature active: both are created, and the recorded entries no longer
        // carry the (already-evaluated) condition.
        p.active_features = vec!["Pro".into()];
        let out = expand_shortcuts(&p, dir, false, ShortcutOptions::default());
        let names: Vec<&str> = out.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["ProTool", "Base"]);
        assert!(out.iter().all(|e| e.feature.is_empty()));
    }
}
