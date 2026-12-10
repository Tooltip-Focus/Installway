// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Gaëtan Dezeiraud, Louis Pinaud

//! UAC elevation for installs to admin-only locations. Two sides of the same
//! named-pipe protocol: [`run_elevated_install`] runs in the main UI process
//! (spawns the elevated worker, relays progress), [`run_as_worker`] runs in that
//! `--elevated-worker` subprocess (does the install + finalize).

use anyhow::Result;
use common::elevation::{InstallWorkerCommand, WorkerEvent, send};
use std::sync::{Arc, Mutex};

/// Runs the elevated worker subprocess side: connect to the main-process pipe,
/// read the install command, perform install + finalize, stream events back.
pub fn run_as_worker(pipe_name: &str) -> Result<()> {
    let handle = common::elevation::connect_pipe_client(pipe_name)?;
    let mut pipe = common::elevation::open_pipe_handle(handle);
    let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    if let Err(e) = common::elevation::watch_cancel(&pipe, cancel.clone()) {
        common::log::warn(format!("cancel unavailable: {e:#}"));
    }

    // Resolved in `main::run` from the `--lang` the parent forwarded.
    let translator = common::i18n::Translator::for_lang(common::i18n::current_lang());

    let line = common::elevation::read_line_unbuffered(&mut pipe)?;
    let cmd: InstallWorkerCommand = serde_json::from_str(line.trim())?;

    crate::install::set_shortcut_options(crate::install::ShortcutOptions {
        ignore_desktop: cmd.ignore_desktop_shortcuts,
        ignore_start_menu: cmd.ignore_start_menu_shortcuts,
    });

    let mut loaded = match crate::payload::load_and_verify() {
        Ok(l) => l,
        Err(e) => {
            let _ = send(
                &mut pipe,
                &WorkerEvent::Error {
                    msg: format!("{e:#}"),
                },
            );
            return Ok(());
        }
    };

    // Resolve feature packs (machine-wide install) from the inputs the main
    // process forwarded, and filter the manifest before staging.
    crate::extract::resolve_and_filter(&mut loaded, &cmd.install_dir, true, &cmd.plugin_inputs);

    // Arc<Mutex> because rayon may call the progress callback from multiple threads.
    let pipe_shared: Arc<Mutex<std::fs::File>> = Arc::new(Mutex::new(pipe));
    let progress_fn: common::ProgressFn = {
        let ps = pipe_shared.clone();
        Arc::new(move |done, total, name| {
            if let Ok(mut p) = ps.lock() {
                let _ = send(
                    &mut *p,
                    &WorkerEvent::Progress {
                        done,
                        total,
                        name: name.to_string(),
                    },
                );
            }
        })
    };

    let ctx = crate::extract::InstallCtx {
        install_dir: cmd.install_dir.clone(),
        payload: &loaded.payload,
        archive_bytes: loaded.archive(),
        cancel,
        on_progress: progress_fn,
        plugin_inputs: cmd.plugin_inputs,
        // This worker only runs after the main process needed elevation, i.e. a
        // machine-wide install.
        requires_admin: true,
        hwnd_parent: 0, // elevated subprocess: no dialog, force-kill silently
        translator,
    };

    let event = match crate::install::run(&ctx, &loaded.uninstaller_bytes) {
        Ok(()) => WorkerEvent::Done,
        Err(e) => WorkerEvent::Error {
            msg: format!("{e:#}"),
        },
    };
    if let Ok(mut p) = pipe_shared.lock() {
        let _ = send(&mut *p, &event);
    }
    Ok(())
}

pub use common::elevation::UacCancelledError;

/// Main-process orchestrator: create pipe, trigger UAC, relay WorkerEvent lines
/// via `on_progress`. Returns `Ok(())` on Done, `Err(UacCancelledError)` if
/// the user declines, or a plain anyhow error for other failures.
pub fn run_elevated_install(
    install_dir: &std::path::Path,
    plugin_inputs: &common::plugin::InputsByPlugin,
    on_progress: impl FnMut(u64, u64, &str),
) -> anyhow::Result<()> {
    let opts = crate::install::shortcut_options();
    common::elevation::run_elevated_relay(
        Some(&InstallWorkerCommand {
            install_dir: install_dir.to_path_buf(),
            plugin_inputs: plugin_inputs.clone(),
            ignore_desktop_shortcuts: opts.ignore_desktop,
            ignore_start_menu_shortcuts: opts.ignore_start_menu,
        }),
        on_progress,
    )
}
