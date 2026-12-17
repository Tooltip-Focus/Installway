// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Gaëtan Dezeiraud, Louis Pinaud

pub mod assoc;
pub mod elevation;
pub mod error;
pub mod exitcode;
pub mod i18n;
pub mod lock;
pub mod log;
pub mod model;
#[cfg(windows)]
pub mod pak;
pub mod paths;
pub mod plugin;
pub mod registry;
pub mod shortcuts;
pub mod utils;
pub mod win32;
pub mod window_placement;

/// Progress callback shared by the installer and uninstaller UI/worker paths.
pub type ProgressFn = std::sync::Arc<dyn Fn(u64, u64, &str) + Send + Sync>;
