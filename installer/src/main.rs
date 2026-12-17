// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Gaëtan Dezeiraud, Louis Pinaud

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[cfg(feature = "hintway")]
mod analytics;
mod archive;
mod elevation;
mod extract;
mod install;
mod payload;
mod proc;
mod ui;

use anyhow::{Context, Result};
use clap::Parser;
use common::exitcode::IwExitCode;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use windows::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
use windows::core::PCWSTR;

#[derive(Parser)]
#[command(
    name = "installer",
    disable_help_flag = true,
    disable_version_flag = true
)]
struct Cli {
    /// Target install directory (optional; used with `--silent` / `--minimal`).
    /// Falls back to `INSTALLWAY_PATH`, then the per-app default.
    install_dir: Option<String>,

    /// Silent (non-interactive) install.
    #[arg(long)]
    silent: bool,

    /// Internal: run as the elevated worker, streaming events back over the
    /// named pipe whose name is given here. Spawned via UAC by the main process.
    #[arg(long, hide = true, value_name = "PIPE")]
    elevated_worker: Option<String>,

    /// Internal: plugin-host child. Values are `<dll> <func> [pages_pipe]
    /// [progress_pipe]`; the context arrives on stdin. Re-launched as an
    /// isolated process so a crashing plugin can't stall the install.
    #[arg(long, hide = true, num_args = 2..=4, value_names = ["DLL", "FUNC", "PAGES", "PROGRESS"])]
    run_plugin: Option<Vec<String>>,

    /// Compact auto-update UI (icon + progress only).
    #[arg(long)]
    minimal: bool,

    /// Launch the product after a successful install.
    #[arg(long)]
    launch: bool,

    /// Verify the embedded payload + signature, print a summary, and exit.
    #[arg(long)]
    verify: bool,

    /// Re-hash the installed files against the recorded manifest, then exit.
    #[arg(long = "verify-install")]
    verify_install: bool,

    /// Override the UI language (2-letter ISO code, e.g. `fr`).
    #[arg(long)]
    lang: Option<String>,

    /// Skip creating desktop shortcuts.
    #[arg(long)]
    ignore_desktop_shortcuts: bool,

    /// Skip creating Start Menu shortcuts.
    #[arg(long)]
    ignore_start_menu_shortcuts: bool,

    /// Show the Choose-location page even if the build set `skip_path`.
    /// Honored only when the build set `allow_force_path_window_state`.
    #[arg(long)]
    force_show_path_window: bool,

    /// Dev-only: render one UI view with sample data, no payload needed
    /// (`license` | `choose` | `progress` | `done` | `error` | `minimal`),
    /// optionally suffixed with `-win32` to force the legacy backend.
    #[cfg(debug_assertions)]
    #[arg(long)]
    preview: Option<String>,
}

fn main() -> ExitCode {
    common::window_placement::capture_launch_monitor();
    let cli = Cli::parse();

    // Diagnostic / headless modes report errors as text on the parent console
    // (+ a non-zero exit code) instead of a modal dialog, so CI and scripted
    // callers get a parseable result. Interactive (wizard / minimal) keeps the
    // modal.
    let console_mode = cli.silent || cli.verify || cli.verify_install;

    let result = run(cli);

    #[cfg(feature = "hintway")]
    {
        if let Err(e) = &result {
            analytics::error(analytics::classify_error(e));
        }
        analytics::shutdown();
    }

    let iw_exit_code: IwExitCode = match result {
        Ok(exit) => exit,
        Err(e) => {
            if console_mode {
                attach_console();
                eprintln!("Error: {e:#}");
            } else {
                report_fatal(&format!("{e:#}"));
            }
            IwExitCode::from_error(&e)
        }
    };

    ExitCode::from(iw_exit_code)
}

fn run(cli: Cli) -> Result<IwExitCode> {
    let translator = common::i18n::Translator::detect(cli.lang.as_deref());
    // Record the resolved language process-wide so plugin contexts and the
    // elevated worker (spawned with `--lang`) carry it.
    translator.set_global();

    // Elevated worker: connect to the main-process pipe, do the install +
    // finalize, stream events back. Spawned via UAC by the main process; needs
    // no payload setup here.
    if let Some(pipe_name) = cli.elevated_worker.as_deref() {
        return match crate::elevation::run_as_worker(pipe_name) {
            Ok(()) => Ok(IwExitCode::Success),
            Err(e) => {
                eprintln!("elevated-worker error: {e:#}");
                Ok(IwExitCode::Failure)
            }
        };
    }

    // Plugin-host child: load the DLL, call the function, exit with its code.
    // The context arrives on stdin; needs no payload. Values are
    // `<dll> <func> [pages_pipe] [progress_pipe]` (clap guarantees the first 2).
    if let Some(args) = cli.run_plugin.as_deref() {
        let code = common::plugin::host_main(
            Path::new(&args[0]),
            &args[1],
            args.get(2).filter(|s| !s.is_empty()).map(String::as_str),
            args.get(3).filter(|s| !s.is_empty()).map(String::as_str),
        );
        std::process::exit(code);
    }

    // Record the shortcut opt-outs process-wide.
    install::set_shortcut_options(install::ShortcutOptions {
        ignore_desktop: cli.ignore_desktop_shortcuts,
        ignore_start_menu: cli.ignore_start_menu_shortcuts,
    });

    // Dev-only: render a single UI view with sample data, no payload needed.
    // e.g. `installer --preview minimal`, `--preview license`.
    #[cfg(debug_assertions)]
    if let Some(view) = cli.preview.as_deref() {
        return ui::preview(view, translator).map(|()| IwExitCode::Success);
    }

    let mut loaded = payload::load_and_verify()?;
    let launch = cli.launch;

    // Determine analytics context now that payload is loaded (version + operation known).
    #[cfg(feature = "hintway")]
    let (hintway_tenant_id, hintway_version, hintway_operation, hintway_lang) = {
        let already = previous_install_dir(&loaded.payload).is_some();
        let op = match (&loaded.payload.kind, already) {
            (common::model::payload_kind::PayloadKind::Patch, _)
            | (common::model::payload_kind::PayloadKind::Full, true) => "update",
            _ => "install",
        };
        (
            loaded.payload.hintway_tenant_id.as_deref(),
            loaded.payload.to_version.as_str(),
            op,
            translator.lang(),
        )
    };

    // Compact auto-start update UI (app-triggered self-update): no license,
    // path picker or buttons - just icon + progress.
    if cli.minimal {
        // Path resolved before `loaded` is moved into the UI: CLI positional,
        // then `INSTALLWAY_PATH`, then the per-app default.
        let path = resolve_install_path(cli.install_dir.as_deref(), &loaded.payload);
        #[cfg(feature = "hintway")]
        analytics::init(
            hintway_tenant_id,
            hintway_version,
            hintway_operation,
            "minimal",
            if common::paths::is_machine_location(&path) {
                "admin"
            } else {
                "user"
            },
            hintway_lang,
            ui::backend_name(),
        );
        return ui::run_minimal(loaded, path, launch, translator).map(|()| IwExitCode::Success);
    }

    if cli.silent {
        let path = resolve_install_path(cli.install_dir.as_deref(), &loaded.payload);
        #[cfg(feature = "hintway")]
        analytics::init(
            hintway_tenant_id,
            hintway_version,
            hintway_operation,
            "silent",
            if common::paths::is_machine_location(&path) {
                "admin"
            } else {
                "user"
            },
            hintway_lang,
            // Silent draws nothing, so probing a UI backend would be misleading.
            "none",
        );
        return run_silent(loaded, path, launch, translator).map(|()| IwExitCode::Success);
    }

    // Diagnostic: re-hash installed files against the manifest in the data dir.
    // The metadata lives in the machine-wide (%ProgramData%) or per-user
    // (%LOCALAPPDATA%) dir depending on how it was installed; check both.
    if cli.verify_install {
        attach_console();
        let (data_dir, _) = extract::prior_install_info(&loaded.payload)
            .context("resolve data dir - is this product installed?")?;
        return extract::verify_install(&data_dir).map(|()| IwExitCode::Success);
    }

    if cli.verify {
        attach_console();
        // Hash and signature already passed in `load_and_verify`; also parse
        // the archive index, so a payload this stub cannot read (a stub from
        // before PakLib payloads) fails the builder's self-verify.
        archive::PayloadArchive::open(loaded.archive())?;
        let mut license = match &loaded.payload.license_text {
            Some(t) => format!("custom ({} bytes)", t.len()),
            None => "built-in placeholder".to_string(),
        };
        for (lang, t) in &loaded.payload.license_texts {
            license += &format!(", {lang} ({} bytes)", t.len());
        }
        println!(
            "OK: {} {} -> {} (payload {} bytes verified)\nLicense: {}",
            match loaded.payload.kind {
                common::model::payload_kind::PayloadKind::Full => "FULL",
                common::model::payload_kind::PayloadKind::Patch => "PATCH",
            },
            loaded
                .payload
                .from_version
                .clone()
                .unwrap_or_else(|| "(fresh)".to_string()),
            loaded.payload.to_version,
            loaded.archive().len(),
            license,
        );
        return Ok(IwExitCode::Success);
    }

    let prior = previous_install_dir(&loaded.payload);
    let already_installed = prior.is_some();
    // cli.install_dir is set when the wizard re-launches itself as admin so
    // the elevated process pre-fills the path the user originally chose.
    let default_path = cli
        .install_dir
        .as_deref()
        .map(PathBuf::from)
        .or(prior)
        .unwrap_or_else(|| default_install_path(&loaded.payload));

    // Opt-in: an upgrade over an existing install uses the compact UI when the
    // new payload asks for it. First install always uses the full wizard.
    if already_installed && loaded.payload.upgrade_minimal_ui {
        return ui::run_minimal(loaded, default_path, launch, translator)
            .map(|()| IwExitCode::Success);
    }

    // Lifts only the build-time `skip_path`: an existing install still skips Choose.
    if cli.force_show_path_window && loaded.payload.allow_force_path_window_state {
        loaded.payload.skip_path = false;
    }

    #[cfg(feature = "hintway")]
    analytics::init(
        hintway_tenant_id,
        hintway_version,
        hintway_operation,
        "interactive",
        "unknown",
        hintway_lang,
        ui::backend_name(),
    );

    // Save before `loaded` is moved into the UI call below.
    #[cfg(feature = "hintway")]
    let loaded_publisher = loaded.payload.publisher.clone();
    #[cfg(feature = "hintway")]
    let loaded_product_id = loaded.payload.product_id.clone();

    // Extract any `ui = true` plugin DLLs for the wizard to query step by step.
    let self_exe = std::env::current_exe()?;
    let ui_plugins =
        extract::extract_ui_plugins(&loaded.payload, &default_path, &self_exe, loaded.archive());

    ui::run_wizard(
        loaded,
        default_path,
        launch,
        already_installed,
        translator,
        ui_plugins,
    )?;

    // Privilege is determined inside the UI (path chosen by user + UAC).
    // Read it from the written installer_info.json so app_exit carries the real value.
    #[cfg(feature = "hintway")]
    if let Some((_, info)) =
        extract::prior_install_info_by_ids(&loaded_publisher, &loaded_product_id)
    {
        analytics::set_privilege(info.requires_admin);
    }

    Ok(IwExitCode::Success)
}

/// Attach to the parent console so output from this GUI-subsystem binary is
/// visible.
fn attach_console() {
    unsafe {
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

fn run_silent(
    mut loaded: payload::LoadedPayload,
    install_dir: PathBuf,
    launch: bool,
    translator: common::i18n::Translator,
) -> Result<()> {
    attach_console();
    println!(
        "Silent install: {} {} -> {}",
        loaded.payload.product,
        loaded.payload.to_version,
        install_dir.display()
    );
    let progress = Arc::new(|done: u64, total: u64, name: &str| {
        if let Some(pct) = (done * 100).checked_div(total) {
            println!("[{:>3}%] {}", pct, name);
        }
    }) as common::ProgressFn;

    // No interactive UI: plugin pages fall back to their declared defaults.
    let plugin_inputs = ui::headless_plugin_inputs(&loaded, &install_dir)?;

    // Machine-wide iff the target is a shared location (Program Files, etc.).
    // Silent runs have no auto-elevation, so location is the only signal.
    let requires_admin = common::paths::is_machine_location(&install_dir);
    // Resolve feature packs from the headless answers and filter the manifest.
    extract::resolve_and_filter(&mut loaded, &install_dir, requires_admin, &plugin_inputs);
    let ctx = extract::InstallCtx {
        install_dir: install_dir.clone(),
        payload: &loaded.payload,
        archive_bytes: loaded.archive(),
        cancel: Arc::new(AtomicBool::new(false)),
        on_progress: progress,
        plugin_inputs,
        requires_admin,
        hwnd_parent: 0,
        translator,
    };
    install::run(&ctx, &loaded.uninstaller_bytes)?;

    if launch && let Some(exe_name) = loaded.payload.manifest.exe.as_deref() {
        install::launch_product(&install_dir, Some(exe_name))?;
        println!("Launched {}", exe_name);
    }
    println!("Done.");
    Ok(())
}

/// Resolve the target dir for headless / compact modes: explicit CLI value,
/// then `INSTALLWAY_PATH`, then the per-app default.
fn resolve_install_path(
    cli_path: Option<&str>,
    payload: &common::model::installer_payload::InstallerPayload,
) -> PathBuf {
    if let Some(p) = cli_path {
        return PathBuf::from(p);
    }
    if let Ok(p) = std::env::var("INSTALLWAY_PATH") {
        return PathBuf::from(p);
    }
    default_install_path(payload)
}

fn default_install_path(payload: &common::model::installer_payload::InstallerPayload) -> PathBuf {
    // Already installed? Propose the same folder so a reinstall/update lands in
    // place (the user can still change it on the Choose page).
    if let Some(prev) = previous_install_dir(payload) {
        return prev;
    }
    // Per-app default from the build (env tokens expanded), if set.
    if let Some(dir) = payload.default_install_dir.as_deref() {
        let expanded = common::utils::expand_env(dir);
        let trimmed = expanded.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    // Else a user-local path, no admin needed.
    let product = &payload.product;
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        return PathBuf::from(local).join("Programs").join(product);
    }
    if let Some(home) = std::env::var_os("USERPROFILE") {
        return PathBuf::from(home).join(product);
    }
    PathBuf::from(format!(r"C:\Users\Public\{}", product))
}

/// The folder this product was last installed to, or `None` if never installed
/// or the recorded path is empty.
fn previous_install_dir(
    payload: &common::model::installer_payload::InstallerPayload,
) -> Option<PathBuf> {
    let (_, info) = extract::prior_install_info(payload)?;
    (!info.install_dir.trim().is_empty()).then(|| PathBuf::from(info.install_dir))
}

fn report_fatal(msg: &str) {
    let text = common::utils::wide(msg);
    let cap = common::utils::wide("Installer error");
    unsafe {
        MessageBoxW(
            None,
            PCWSTR(text.as_ptr()),
            PCWSTR(cap.as_ptr()),
            MB_OK | MB_ICONERROR,
        );
    }
}
