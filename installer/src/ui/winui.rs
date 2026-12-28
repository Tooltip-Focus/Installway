// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Gaëtan Dezeiraud, Louis Pinaud

//! WinUI 3 needs the Windows App SDK runtime. If not present, fallback to win32.

mod banner;
mod icon;
mod minimal;
mod model;
mod plugin_page;
mod wizard;
mod wizard_state;
mod worker;

use anyhow::Result;
use model::{SIGNAL_SINK, Signal, WIZARD};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::WM_CLOSE;
use windows_reactor::{
    ChildrenControl, Grid, GridChildExt, GridLength, HorizontalAlignment, LayoutControl, TextBlock,
    TextTrimming, View,
};
use winui_support::window::WindowHandle;

/// Published once the window is up, for UAC parenting and the close guard.
static MAIN_HWND: WindowHandle = WindowHandle::new();

static INSTALL_RUNNING: AtomicBool = AtomicBool::new(false);

const SUBCLASS_ID: usize = 0x1_5A11;

pub use winui_support::available;
use winui_support::launch_app;

pub fn run(ui_plugins: Option<crate::extract::UiPlugins>) -> Result<()> {
    MAIN_HWND.reset();
    // Shared with every background query, so a detached one can still read it.
    let _ui_guard = ui_plugins.map(|u| {
        let tmp = Arc::new(u.tmp);
        WIZARD.with(|w| {
            *w.borrow_mut() = Some(wizard_state::Wizard::new(
                u.plugins,
                u.base_ctx,
                u.self_exe,
                Some(tmp.clone()),
            ));
        });
        tmp
    });

    launch_app::<wizard::WizardApp>(())?;
    Ok(())
}

/// Run the compact auto-update UI.
pub fn run_minimal() -> Result<()> {
    MAIN_HWND.reset();
    launch_app::<minimal::Minimal>(true)?;
    Ok(())
}

/// Called from the first render, by which point the window exists.
pub(in crate::ui::winui) fn attach_window(sink: model::AsyncValue<Signal>) {
    if let Ok(mut slot) = SIGNAL_SINK.lock() {
        *slot = Some(sink);
    }
    let raw = active_hwnd();
    if raw == 0 {
        return;
    }
    unsafe {
        let _ = SetWindowSubclass(HWND(raw as *mut _), Some(close_guard), SUBCLASS_ID, 0);
    }
}

/// Swallow `WM_CLOSE` while installing so the X cannot kill a half-applied
/// install; the wizard confirms, then cancels cooperatively.
unsafe extern "system" fn close_guard(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    if msg == WM_CLOSE && INSTALL_RUNNING.load(Ordering::Relaxed) {
        model::raise(Signal::CloseRequested);
        return LRESULT(0);
    }
    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}

pub(super) fn set_install_running(on: bool) {
    INSTALL_RUNNING.store(on, Ordering::Relaxed);
}

/// Parent for the UAC prompt and the folder picker; `0` before the window exists.
pub(super) fn active_hwnd() -> isize {
    MAIN_HWND.active()
}

/// Clears the guard first, so a deliberate close is never swallowed.
pub(super) fn close_window() {
    set_install_running(false);
    MAIN_HWND.close();
}

pub(super) fn pick_folder() -> Option<String> {
    use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree};
    use windows::Win32::UI::Shell::{
        FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog, IShellItem,
        SIGDN_FILESYSPATH,
    };

    // Reactor already put this thread in an STA, so no CoInitialize pair here.
    let parent = active_hwnd();
    unsafe {
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let _ = dialog.SetOptions(FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM);
        let owner = (parent != 0).then_some(HWND(parent as *mut _));
        if dialog.Show(owner).is_err() {
            return None;
        }
        let item: IShellItem = dialog.GetResult().ok()?;
        let pwstr = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let s = pwstr.to_string().ok();
        CoTaskMemFree(Some(pwstr.0 as *const _));
        s
    }
}

/// One line that never wraps: a long path loses its middle (`bin\ver…\app.exe`),
/// the part from the last `\` staying whole. Left-aligned, the grid shrinks to
/// its content, so a short path leaves no gap before the file name. `cell`
/// styles both halves alike.
pub(super) fn path_line(text: &str, cell: impl Fn(TextBlock) -> TextBlock) -> View {
    let (head, tail) = text.split_at(text.rfind('\\').unwrap_or(text.len()));
    Grid::new()
        .columns([GridLength::STAR, GridLength::Auto])
        .horizontal_alignment(HorizontalAlignment::Left)
        .children((
            cell(TextBlock::new().text(head))
                .text_trimming(TextTrimming::CharacterEllipsis)
                .grid_column(0),
            cell(TextBlock::new().text(tail)).grid_column(1),
        ))
}

/// Dev-only: render one view, with no install worker.
#[cfg(debug_assertions)]
pub fn preview(view: &str) -> Result<()> {
    if view == "minimal" {
        launch_app::<minimal::Minimal>(false)?;
        return Ok(());
    }
    if view.starts_with("plugin") {
        WIZARD.with(|w| {
            *w.borrow_mut() = Some(wizard_state::Wizard::canned(vec![crate::ui::sample_step()]))
        });
    }

    wizard::set_preview_phase(view);
    launch_app::<wizard::WizardApp>(())?;
    Ok(())
}
