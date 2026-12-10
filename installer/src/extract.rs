// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Gaëtan Dezeiraud, Louis Pinaud

use crate::archive::PayloadArchive;
use anyhow::{Context, Result, bail};
use common::model::feature_mode::FeatureMode;
use common::model::install_info::InstallInfo;
use common::model::installer_payload::InstallerPayload;
use common::model::manifest::Manifest;
use common::model::payload_kind::PayloadKind;
use common::model::plugin_ctx::PluginContext;
use hdiffpatch_rs::patchers::HDiff;
use rayon::prelude::*;
use std::fmt::Display;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const FULL_PREFIX: &str = "full/";

/// Read size for streaming file content (staging copy, hashing).
const CHUNK_SIZE: usize = 1024 * 1024;

/// The error the staging and commit loops stop with once a cancel is requested.
fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    if cancel.load(Ordering::Relaxed) {
        bail!("cancelled by user");
    }
    Ok(())
}

/// A file open, close or move this slow was most likely held by an antivirus.
const SLOW_FILE_CALL: Duration = Duration::from_secs(5);

/// Runs `call` and logs a warning if it takes `SLOW_FILE_CALL` or more.
fn log_if_slow<T>(action: &str, target: impl Display, call: impl FnOnce() -> T) -> T {
    let started = Instant::now();
    let result = call();
    if let Some(warning) = slow_call_warning(action, &target, started.elapsed()) {
        common::log::warn(warning);
    }
    result
}

/// The warning for a call that took `elapsed`, or `None` if it was not slow.
fn slow_call_warning(action: &str, target: &dyn Display, elapsed: Duration) -> Option<String> {
    (elapsed >= SLOW_FILE_CALL).then(|| {
        format!(
            "slow {action} of {target}: {:.1}s, likely an antivirus scan",
            elapsed.as_secs_f64()
        )
    })
}

/// The install dir is not writable due to OS permissions; elevation may help.
#[derive(Debug)]
pub struct PermissionDeniedError;

impl std::fmt::Display for PermissionDeniedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("permission denied")
    }
}

impl std::error::Error for PermissionDeniedError {}

/// A patch was run against the wrong installed version. The install was not
/// modified.
#[derive(Debug)]
pub struct VersionMismatch {
    pub expected_from: String,
    pub found: String,
    pub to_version: String,
}

impl std::fmt::Display for VersionMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let found = if self.found.is_empty() {
            "no version".to_string()
        } else {
            format!("version {}", self.found)
        };
        write!(
            f,
            "This update applies to version {}, but {} is installed. \
             Run the full {} installer instead.",
            self.expected_from, found, self.to_version
        )
    }
}

impl std::error::Error for VersionMismatch {}

/// Reject manifest paths that could escape the install directory. Defense in
/// depth behind the Ed25519 signature: only plain, relative components allowed.
fn safe_rel(rel: &str) -> Result<()> {
    if rel.is_empty() {
        bail!("empty path in manifest");
    }
    let p = Path::new(rel);
    if p.is_absolute() || rel.contains(':') {
        bail!("unsafe absolute path in manifest: {}", rel);
    }
    for c in p.components() {
        match c {
            Component::Normal(_) => {}
            _ => bail!("unsafe path component in manifest: {}", rel),
        }
    }
    Ok(())
}

/// Prefix `\\?\` to lift the 260-char `MAX_PATH` limit. Requires an absolute,
/// backslash-only path, so we normalize first. No-op if already prefixed or
/// unresolvable.
fn long_path(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    if s.starts_with(r"\\?\") {
        return p.to_path_buf();
    }
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        match std::env::current_dir() {
            Ok(cwd) => cwd.join(p),
            Err(_) => return p.to_path_buf(),
        }
    };
    let norm = abs.to_string_lossy().replace('/', "\\");
    if norm.starts_with(r"\\") {
        // UNC: \\server\share -> \\?\UNC\server\share
        PathBuf::from(format!(r"\\?\UNC\{}", norm.trim_start_matches('\\')))
    } else {
        PathBuf::from(format!(r"\\?\{}", norm))
    }
}

/// Turn an IO error into a user-friendly message, calling out a full disk.
fn io_msg(action: &str, path: &Path, e: &std::io::Error) -> String {
    use std::io::ErrorKind;
    // ERROR_DISK_FULL = 112, ERROR_HANDLE_DISK_FULL = 39.
    let raw = e.raw_os_error().unwrap_or(0);
    if e.kind() == ErrorKind::StorageFull || raw == 112 || raw == 39 {
        format!(
            "The disk became full while {} {}. Free up space and try again.",
            action,
            path.display()
        )
    } else {
        format!("Failed {} {}: {}", action, path.display(), e)
    }
}

pub struct InstallCtx<'a> {
    pub install_dir: PathBuf,
    pub payload: &'a InstallerPayload,
    pub archive_bytes: &'a [u8],
    pub cancel: Arc<AtomicBool>,
    pub on_progress: common::ProgressFn,
    /// Collected plugin-page answers, routed per plugin name. Empty when no UI
    /// plugin contributed pages. Passed to each plugin's `up` via `inputs_json`.
    pub plugin_inputs: common::plugin::InputsByPlugin,
    /// Machine-wide install (shared location, or the elevated worker). Selects
    /// the data dir plugins see (`%ProgramData%` vs `%LOCALAPPDATA%`) and the
    /// lock namespace, matching where `install::finalize` writes the metadata.
    pub requires_admin: bool,
    /// Installer window handle (as isize) for the blocking-process TaskDialog.
    /// Pass 0 for headless / elevated-worker paths (triggers silent force-kill).
    pub hwnd_parent: isize,
    /// UI language for the blocking-process dialog strings.
    pub translator: common::i18n::Translator,
}

const TEMP_DIR_NAME: &str = ".installer_tmp";

/// The scratch areas under `<install_dir>/.installer_tmp`: `staged/` holds
/// rebuilt file content before it is committed, `backup/` holds the previous
/// version of anything the commit overwrites or removes, and the journal at
/// `root` records what to undo if the commit is interrupted.
struct TempAreas {
    root: PathBuf,
    staged: PathBuf,
    backup: PathBuf,
}

impl TempAreas {
    /// Roll back a commit an earlier run left half-applied, then start from
    /// empty scratch areas. A leftover temp with no journal means a previous
    /// run was interrupted during staging (live install untouched), so discard
    /// it and start over; correct files are hash-skipped during staging.
    fn prepare(install_dir: &Path) -> Result<Self> {
        let root = install_dir.join(TEMP_DIR_NAME);

        // Roll back a commit interrupted by a previous run before doing anything.
        recover_if_interrupted(&root, install_dir);

        let areas = Self {
            staged: root.join("staged"),
            backup: root.join("backup"),
            root,
        };
        if areas.root.exists() {
            common::log::warn("discarding leftover staging from a previous incomplete run");
        }
        let _ = fs::remove_dir_all(&areas.root);
        fs::create_dir_all(&areas.staged).context("create staging dir")?;
        fs::create_dir_all(&areas.backup).context("create backup dir")?;
        Ok(areas)
    }
}

/// Pre-flight gates, in the order the install depends on them: refuse a patch
/// aimed at the wrong installed version (nothing touched yet), then confirm the
/// destination is writable and roomy, then close anything running from it.
///
/// Every failure here leaves the live install untouched.
fn check_preconditions(ctx: &InstallCtx<'_>) -> Result<()> {
    if ctx.payload.force_reinstall {
        common::log::info("force_reinstall set: skipping version check, reinstalling from scratch");
    }

    if ctx.payload.kind == PayloadKind::Patch && !ctx.payload.force_reinstall {
        let expected_from = ctx
            .payload
            .from_version
            .as_deref()
            .context("patch payload missing from_version")?;
        // Current version lives in the data dir (not the app folder), which is
        // machine-wide or per-user depending on how it was installed.
        let current = installed_version(ctx.payload);
        let current_ref = current.as_deref().unwrap_or("");
        if current_ref != expected_from {
            common::log::error(format!(
                "patch refused: expected from_version={} found={}",
                expected_from, current_ref
            ));
            // Pre-flight refusal, nothing touched. Typed error so the caller
            // can return a distinct exit code.
            return Err(anyhow::Error::new(VersionMismatch {
                expected_from: expected_from.to_string(),
                found: current_ref.to_string(),
                to_version: ctx.payload.to_version.clone(),
            }));
        }
    }

    check_writable(&ctx.install_dir)?;

    check_disk_space(&ctx.install_dir, &ctx.payload.manifest, ctx.payload.kind)?;

    // Close any process running from the install dir before writing files.
    let pcb = ctx.on_progress.clone();
    crate::proc::ensure_closed(
        &ctx.install_dir,
        ctx.hwnd_parent,
        ctx.translator,
        &ctx.cancel,
        &move |msg| pcb(0, 0, msg),
    )
}

/// Runs `work` on every item across the rayon pool, largest first: each idle
/// worker takes the largest item left, so a big file starts at once instead of
/// finishing the phase alone while every other core waits. `init` builds each
/// worker's state, as with `map_init`. Results come back in `items` order.
fn largest_first<T, S, R>(
    items: &[T],
    size: impl Fn(&T) -> u64,
    init: impl Fn() -> S + Sync,
    work: impl Fn(&mut S, &T) -> R + Sync,
) -> Vec<R>
where
    T: Sync,
    R: Send,
{
    let mut order: Vec<usize> = (0..items.len()).collect();
    // Stable: equal sizes keep their `items` order.
    order.sort_by_key(|&index| std::cmp::Reverse(size(&items[index])));
    let next = AtomicUsize::new(0);
    let mut results: Vec<(usize, R)> = rayon::broadcast(|_| {
        let mut state = None;
        let mut results = Vec::new();
        while let Some(&index) = order.get(next.fetch_add(1, Ordering::Relaxed)) {
            let state = state.get_or_insert_with(&init);
            results.push((index, work(state, &items[index])));
        }
        results
    })
    .into_iter()
    .flatten()
    .collect();
    results.sort_unstable_by_key(|&(index, _)| index);
    results.into_iter().map(|(_, result)| result).collect()
}

/// PHASE 1: build every new/changed file under `temp.staged`, verified by hash.
/// The live install is not touched, so cancelling or crashing here leaves it
/// intact. Returns the sorted set of relative paths that need committing; files
/// already correct on disk are hash-skipped and left out of it.
///
/// Files are independent, so staging fans out across cores, largest first;
/// each worker has its own archive view over the shared mmap slice (one index
/// parse per core, not per file).
fn stage_all(ctx: &InstallCtx<'_>, temp: &TempAreas, total_bytes: u64) -> Result<Vec<String>> {
    let done = AtomicU64::new(0);

    // Sorted by name: files of equal size start in that order, and results
    // (hence the first error reported) come back in it.
    let mut entries: Vec<(&String, &common::model::file_entry::FileEntry)> =
        ctx.payload.manifest.files.iter().collect();
    entries.sort_by(|a, b| a.0.cmp(b.0));

    let staged: Vec<Result<Option<String>>> = largest_first(
        &entries,
        |&(_, entry)| entry.size,
        || PayloadArchive::open(ctx.archive_bytes),
        |archive, &(rel, entry)| -> Result<Option<String>> {
            check_cancel(&ctx.cancel)?;

            safe_rel(rel).inspect_err(|e| {
                common::log::error(format!("rejected path: {e:#}"));
            })?;

            let dest = long_path(&ctx.install_dir.join(rel));
            // Counts `n` more bytes done and shows `rel` as the file in progress.
            let advance = |n: u64| {
                let now = done.fetch_add(n, Ordering::Relaxed) + n;
                (ctx.on_progress)(now, total_bytes, rel);
            };
            advance(0);

            // Hash-skip if already correct (disabled in force_reinstall). A
            // cancel cutting the hash short falls through to `stage_file`,
            // which stops on it before writing anything.
            if dest.exists()
                && !ctx.payload.force_reinstall
                && let Ok(h) = hash_file(&dest, &ctx.cancel)
                && h == entry.hash
            {
                common::log::info(format!("skip (hash match): {}", rel));
                advance(entry.size);
                return Ok(None);
            }

            let archive = archive.as_ref().map_err(|e| anyhow::anyhow!("{e:#}"))?;
            let staged_path = temp.staged.join(staged_name(rel));
            stage_file(ctx, archive, rel, entry, &dest, &staged_path, &advance)?;
            Ok(Some(rel.clone()))
        },
    );

    // Surface the first staging error (cancel included); live install untouched.
    let mut to_commit: Vec<String> = Vec::new();
    for r in staged {
        match r {
            Ok(Some(rel)) => to_commit.push(rel),
            Ok(None) => {}
            Err(e) => {
                common::log::warn(format!("staging failed/cancelled: {e:#}"));
                return Err(e);
            }
        }
    }
    to_commit.sort(); // parallel completion order is nondeterministic
    Ok(to_commit)
}

/// Which live files this run should remove: the manifest's `deleted_files` that
/// actually exist, plus - when purging is on - anything in the install dir this
/// build does not know about. Unsafe paths are skipped, not fatal.
///
/// Order matters to the caller: manifest deletions first, then purged orphans
/// in `collect_files` order.
fn plan_deletions(ctx: &InstallCtx<'_>) -> Vec<String> {
    let manifest = &ctx.payload.manifest;

    let mut deleted: Vec<String> = Vec::new();
    for rel in &manifest.deleted_files {
        if safe_rel(rel).is_err() {
            common::log::warn(format!("skipping unsafe deleted_files entry: {}", rel));
            continue;
        }
        if long_path(&ctx.install_dir.join(rel)).exists() {
            deleted.push(rel.clone());
        }
    }

    // Clean slate: also remove existing files not in this build. Two triggers:
    //   - `force_reinstall` (dev flag), or
    //   - `purge_unknown_files` on a Full payload (opt-in at build time, so an
    //     upgrade/reinstall from a full version drops leftover unknown files).
    // Patches never purge: their manifest is incremental, so "unknown" files are
    // expected. Removals are backed up like any delete, so still rollback-safe.
    let purge_orphans = ctx.payload.force_reinstall
        || (ctx.payload.purge_unknown_files && ctx.payload.kind == PayloadKind::Full);
    if purge_orphans && let Ok(existing) = common::utils::collect_files(&ctx.install_dir) {
        let scheduled: std::collections::HashSet<&str> =
            deleted.iter().map(String::as_str).collect();
        let mut orphans: Vec<String> = Vec::new();
        for rel in existing {
            if rel.split('/').next() == Some(TEMP_DIR_NAME)
                || manifest.files.contains_key(&rel)
                || scheduled.contains(rel.as_str())
                || safe_rel(&rel).is_err()
            {
                continue;
            }
            common::log::info(format!("purge: removing unknown file {}", rel));
            orphans.push(rel);
        }
        deleted.extend(orphans);
    }

    deleted
}

/// PHASE 2: swap staged content into place and prove it landed intact.
///
/// Runs inside the journalled transaction the caller opened with
/// `write_journal`: every failure path rolls the install back to its previous
/// state before returning, leaving the caller to clear the temp dir. On success
/// the journal is dropped so recovery won't fire on the next launch.
fn commit_and_validate(
    ctx: &InstallCtx<'_>,
    temp: &TempAreas,
    to_commit: &[String],
    deleted: &[String],
    total_bytes: u64,
) -> Result<()> {
    let commit_result = (|| -> Result<()> {
        for rel in to_commit {
            check_cancel(&ctx.cancel)?;
            commit_one(&ctx.install_dir, &temp.staged, &temp.backup, rel)?;
        }
        for rel in deleted {
            check_cancel(&ctx.cancel)?;
            backup_then_remove(&ctx.install_dir, &temp.backup, rel)?;
        }
        Ok(())
    })();

    if let Err(e) = commit_result {
        common::log::error(format!("commit failed: {e:#} - rolling back"));
        rollback(&temp.root, &ctx.install_dir, to_commit, deleted);
        return Err(e).context("install failed and was rolled back");
    }

    if let Err(e) = validate_and_repair(ctx, temp, to_commit, total_bytes) {
        rollback(&temp.root, &ctx.install_dir, to_commit, deleted);
        return Err(e);
    }

    // Validated - drop the journal so recovery won't fire.
    let _ = fs::remove_file(journal_path(&temp.root));

    if !deleted.is_empty() {
        common::utils::prune_empty_dirs(&long_path(&ctx.install_dir));
    }
    Ok(())
}

/// Validate that every staged file landed at its final path.
///
/// Full payload bytes were already checked against the manifest's BLAKE3 while
/// they were streamed to `staged/`; patch output is likewise hashed before it
/// is accepted. Commit then uses same-volume renames, which move the file
/// object without copying or rewriting its contents. Re-hashing every final
/// path here would therefore read the complete install a second time (and
/// commonly trigger another antivirus scan) without validating any new byte
/// transformation. Presence, file type and length are the properties that can
/// change during commit, so keep the cheap checks here. Repairs pass through
/// `stage_file` again, and `--verify-install` still performs a full content
/// hash.
fn validate_and_repair(
    ctx: &InstallCtx<'_>,
    temp: &TempAreas,
    to_commit: &[String],
    total_bytes: u64,
) -> Result<()> {
    let manifest = &ctx.payload.manifest;

    (ctx.on_progress)(
        total_bytes,
        total_bytes,
        &ctx.translator.get("install.progress_verifying"),
    );
    common::log::info(format!("validating {} committed file(s)", to_commit.len()));
    let validation_started = Instant::now();
    let mut invalid = invalid_committed_files(&ctx.install_dir, manifest, to_commit, &ctx.cancel);
    common::log::info(format!(
        "commit validation finished in {}ms",
        validation_started.elapsed().as_millis()
    ));

    // A cancel during validation short-circuits the remaining files; the
    // caller rolls back so the live install returns to its previous version
    // rather than half-committed.
    if ctx.cancel.load(Ordering::Relaxed) {
        common::log::warn("cancelled by user during validation - rolling back");
        bail!("cancelled by user");
    }

    // Repair before a full rollback: invalid content is reproducible from the
    // payload, and rewriting to a fresh location dodges transient glitches.
    // Backups stay untouched so rollback remains possible.
    if !invalid.is_empty() {
        common::log::warn(format!(
            "{} file(s) failed post-install validation - attempting repair from payload",
            invalid.len()
        ));
        for attempt in 1..=REPAIR_ATTEMPTS {
            (ctx.on_progress)(
                total_bytes,
                total_bytes,
                &ctx.translator.get("install.progress_repairing"),
            );
            if let Err(e) = repair_invalid_files(ctx, temp, &invalid) {
                common::log::error(format!("repair attempt {} failed: {e:#}", attempt));
                break;
            }
            invalid = invalid_committed_files(&ctx.install_dir, manifest, &invalid, &ctx.cancel);
            if invalid.is_empty() {
                common::log::info(format!("repair succeeded on attempt {}", attempt));
                break;
            }
            common::log::warn(format!(
                "{} file(s) still invalid after repair attempt {}",
                invalid.len(),
                attempt
            ));
        }
    }

    // Repair exhausted and files are still invalid - the caller rolls back to the
    // previous version.
    if !invalid.is_empty() {
        common::log::error(format!(
            "post-install validation failed for {} file(s) after repair - rolling back",
            invalid.len()
        ));
        bail!(
            "{} installed file(s) failed validation and could not be repaired; \
             the install was rolled back to the previous version",
            invalid.len()
        );
    }
    common::log::info(format!("validated {} committed file(s)", to_commit.len()));
    Ok(())
}

/// Return committed paths that did not land as a regular file of the manifest
/// size. Content was already BLAKE3-verified in `stage_file`; commit only
/// renames that same file object, so a second content pass is redundant.
fn invalid_committed_files(
    install_dir: &Path,
    manifest: &Manifest,
    committed: &[String],
    cancel: &AtomicBool,
) -> Vec<String> {
    committed
        .par_iter()
        .filter_map(|rel| {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            let issue = match manifest.files.get(rel) {
                None => Some("missing from manifest".to_string()),
                Some(entry) => match fs::metadata(long_path(&install_dir.join(rel))) {
                    Ok(metadata) if !metadata.is_file() => Some("not a regular file".to_string()),
                    Ok(metadata) if metadata.len() != entry.size => Some(format!(
                        "wrong size: expected {}, got {}",
                        entry.size,
                        metadata.len()
                    )),
                    Ok(_) => None,
                    Err(e) => Some(format!("missing or unreadable: {e}")),
                },
            };
            issue.map(|issue| {
                common::log::warn(format!("{rel} invalid after commit: {issue}"));
                rel.clone()
            })
        })
        .collect()
}

/// A completed [`install`]. `install::run` keeps it alive across its metadata
/// step: dropping the lock earlier would let a second installer start staging
/// while this one still writes metadata/registry state.
pub struct Installed {
    _lock: InstallLock,
    /// Directories this run created, recorded for the uninstaller.
    pub created_dirs: Vec<PathBuf>,
}

pub fn install(ctx: &InstallCtx<'_>) -> Result<Installed> {
    let manifest = &ctx.payload.manifest;

    // Log to %TEMP% so diagnostics survive when the install dir isn't writable.
    // Named by product_id (filesystem-safe, stable across versions).
    common::log::init(common::log::log_path_installer_temp(
        &ctx.payload.product_id,
        std::process::id(),
    ));
    common::log::prune_temp_logs(&ctx.payload.product_id, 14);
    let started = std::time::Instant::now();
    common::log::info(format!(
        "install start: product={} version={} kind={:?} install_dir={}",
        ctx.payload.product,
        ctx.payload.to_version,
        ctx.payload.kind,
        ctx.install_dir.display()
    ));
    common::log::info(format!(
        "payload {} bytes, {} files, deleted {}",
        ctx.archive_bytes.len(),
        manifest.files.len(),
        manifest.deleted_files.len()
    ));

    // Single-instance lock per install dir, so two runs can't race on the temp
    // dirs. OS frees it on exit or crash.
    let install_lock = acquire_install_lock(&ctx.install_dir, ctx.requires_admin)?;

    // Before anything touches the disk: what is missing now is what this run
    // creates, so the uninstaller never removes a folder that was already there.
    let created_dirs = dirs_to_create(&ctx.install_dir, manifest);

    check_preconditions(ctx)?;

    // Pre-install plugins run before any file is staged, so a required failure
    // aborts cleanly (live install untouched).
    run_payload_plugins(ctx, common::model::plugin_phase::PluginPhase::PreInstall)?;

    let temp = TempAreas::prepare(&ctx.install_dir)?;

    let total_bytes: u64 = manifest.files.values().map(|e| e.size).sum();

    // Validate the embedded archive up front (clean error if corrupt) before the
    // parallel workers each open their own view of it. Deliberately outside the
    // staging call below: a corrupt archive returns without clearing the temp dir,
    // as it always has.
    PayloadArchive::open(ctx.archive_bytes)?;

    let to_commit = match stage_all(ctx, &temp, total_bytes) {
        Ok(v) => v,
        Err(e) => {
            cleanup(&temp.root);
            return Err(e);
        }
    };

    // ---- PHASE 2: COMMIT ----------------------------------------------
    // Swap staged files into place. A journal records every touched path so an
    // interruption can be rolled back.
    let deleted = plan_deletions(ctx);

    if to_commit.is_empty() && deleted.is_empty() {
        common::log::info("nothing to commit (already up to date)");
    } else {
        common::log::info(format!(
            "committing {} file(s), deleting {}",
            to_commit.len(),
            deleted.len()
        ));
        (ctx.on_progress)(
            total_bytes,
            total_bytes,
            &ctx.translator.get("install.progress_finalizing"),
        );
        // Outside the transaction below: a journal that cannot be written
        // returns without clearing the temp dir, as it always has.
        write_journal(&temp.root, &to_commit, &deleted)?;

        if let Err(e) = commit_and_validate(ctx, &temp, &to_commit, &deleted, total_bytes) {
            cleanup(&temp.root);
            return Err(e);
        }
    }

    // Installer metadata is written to the per-user data dir by
    // `install::finalize`, not into the app folder.
    cleanup(&temp.root);

    common::log::info(format!(
        "install complete in {}ms",
        started.elapsed().as_millis()
    ));

    (ctx.on_progress)(
        total_bytes,
        total_bytes,
        &ctx.translator.get("install.progress_done"),
    );
    Ok(Installed {
        _lock: install_lock,
        created_dirs,
    })
}

/// Directories installing `manifest` into `install_dir` creates: the install
/// dir and its ancestors, plus each payload sub-directory, that are not on disk
/// yet. Sorted, without duplicates.
fn dirs_to_create(install_dir: &Path, manifest: &Manifest) -> Vec<PathBuf> {
    let mut dirs = std::collections::BTreeSet::new();
    dirs.extend(install_dir.ancestors().map(Path::to_path_buf));
    for rel in manifest.files.keys() {
        let rel = PathBuf::from(rel.replace('/', "\\"));
        dirs.extend(
            rel.ancestors()
                .skip(1)
                .filter(|a| !a.as_os_str().is_empty())
                .map(|a| install_dir.join(a)),
        );
    }
    dirs.into_iter().filter(|d| is_absent(d)).collect()
}

/// Whether `path` is known not to exist. A path that cannot be checked counts
/// as present, so a folder that was already there is never claimed as created.
fn is_absent(path: &Path) -> bool {
    matches!(path.try_exists(), Ok(false))
}

/// Build the final content for `rel` into `staged_path`, verified by BLAKE3.
/// Tries an in-place patch (against the existing `old` file) first, falls back
/// to the full file from the archive. Does not touch `old`.
///
/// `old` is normally the live install target (staging), but the repair path
/// passes the *backup* copy of the previous version instead - both are valid
/// patch inputs, since the patch was diffed against that previous version.
///
/// `on_chunk` receives the byte count of each chunk copied; a patch, applied in
/// one go, reports the whole file once it is verified. Stops on a cancel.
fn stage_file(
    ctx: &InstallCtx<'_>,
    archive: &PayloadArchive<'_>,
    rel: &str,
    entry: &common::model::file_entry::FileEntry,
    old: &Path,
    staged_path: &Path,
    on_chunk: &dyn Fn(u64),
) -> Result<()> {
    check_cancel(&ctx.cancel)?;
    // Deep install dir + hash names can exceed MAX_PATH.
    let staged_path = &long_path(staged_path);
    // Patch path: apply hdiff(old, patch) → staged_path.
    if ctx.payload.kind == PayloadKind::Patch
        && let Some(patch_info) = &entry.patch
        && old.exists()
    {
        // The builder always writes `patch_info.file` already prefixed
        // with `patches/` (see installer_builder::pack), so it can be
        // used as the archive path as-is.
        let patch_rel = &patch_info.file;
        if let Ok(patch_bytes) = archive.read_entry(patch_rel) {
            let patch_tmp = staged_path.with_extension("patch");
            if fs::write(&patch_tmp, &patch_bytes).is_ok() {
                let ok = run_hdiff(old, &patch_tmp, staged_path);
                let _ = fs::remove_file(&patch_tmp);
                if ok && hash_file(staged_path, &ctx.cancel).ok().as_deref() == Some(&entry.hash) {
                    common::log::info(format!("staged (patch): {}", rel));
                    on_chunk(entry.size);
                    return Ok(());
                }
                common::log::warn(format!("patch unusable, falling back to full: {}", rel));
                let _ = fs::remove_file(staged_path);
            }
        }
    }

    // Full file from the archive, streamed and hashed inline. A cancel leaves the
    // partial file for the caller's staging cleanup.
    let entry_name = format!("{}{}", FULL_PREFIX, rel);
    let entry_rdr = archive.entry(&entry_name)?;
    let mut out = File::create(staged_path)
        .map_err(|e| anyhow::anyhow!("{}", io_msg("creating", staged_path, &e)))?;
    let actual = hash_chunks(
        entry_rdr,
        &ctx.cancel,
        |e| anyhow::Error::new(e).context(format!("read {entry_name} from embedded archive")),
        |chunk| {
            out.write_all(chunk)
                .map_err(|e| anyhow::anyhow!("{}", io_msg("writing", staged_path, &e)))?;
            on_chunk(chunk.len() as u64);
            Ok(())
        },
    )?;
    // The antivirus scans a new file when it is closed.
    log_if_slow("close", rel, || drop(out));
    if actual != entry.hash {
        common::log::error(format!(
            "archive vs manifest hash mismatch: {} (archive={} manifest={})",
            rel, actual, entry.hash
        ));
        let _ = fs::remove_file(staged_path);
        bail!("hash mismatch for {} (archive vs manifest)", rel);
    }
    common::log::info(format!("staged (full): {} ({} bytes)", rel, entry.size));
    Ok(())
}

/// Single-instance lock for one install dir; see [`common::lock`].
pub type InstallLock = common::lock::NamedLock;

fn acquire_install_lock(install_dir: &Path, machine: bool) -> Result<InstallLock> {
    use common::lock::{NamedLock, Scope};

    // Machine-wide installs use the Global\ namespace so two users can't race on
    // the same shared folder; per-user installs stay in the per-session Local\.
    let scope = if machine { Scope::Global } else { Scope::Local };
    NamedLock::acquire(scope, "Install", install_dir).ok_or_else(|| {
        common::log::warn("refused: another installer is already running for this folder");
        anyhow::anyhow!("Another installation for this folder is already in progress.")
    })
}

/// Pre-flight: make sure we can create the install dir and write into it.
/// Catches "user picked C:\Program Files" (needs admin) up front — returns
/// `PermissionDeniedError` so the UI can offer UAC elevation instead of a
/// plain error message.
pub(crate) fn check_writable(dir: &Path) -> Result<()> {
    if let Err(e) = fs::create_dir_all(dir) {
        common::log::error(format!("cannot create {}: {}", dir.display(), e));
        if common::elevation::is_permission_denied(&e) {
            return Err(anyhow::Error::new(PermissionDeniedError));
        }
        anyhow::bail!(
            "Cannot create the install folder:\n{}\n\nChoose a folder you can write to (e.g. under your user folder). ({})",
            dir.display(),
            e
        );
    }
    let probe = long_path(&dir.join(".write_test"));
    match File::create(&probe) {
        Ok(_) => {
            let _ = fs::remove_file(&probe);
            Ok(())
        }
        Err(e) => {
            common::log::error(format!("not writable: {} ({})", dir.display(), e));
            if common::elevation::is_permission_denied(&e) {
                return Err(anyhow::Error::new(PermissionDeniedError));
            }
            bail!(
                "No permission to write to:\n{}\n\nThis location may require administrator rights. Choose another folder (e.g. under your user folder). ({})",
                dir.display(),
                e
            )
        }
    }
}

/// [`check_writable`], then removes the folders it had to create, so a later
/// [`install`] still records them as created by the install.
pub(crate) fn check_writable_dry_run(dir: &Path) -> Result<()> {
    let absent: Vec<&Path> = dir.ancestors().filter(|d| is_absent(d)).collect();
    let result = check_writable(dir);
    // `ancestors` yields deepest first, the order an empty chain unwinds in.
    for d in absent {
        let _ = fs::remove_dir(d);
    }
    result
}

/// Safety margin on top of the estimated payload size.
const SPACE_BUFFER: u64 = 100 * 1024 * 1024; // 100 MB

/// Bytes staging will actually write: files whose dest is missing or whose
/// size differs (those get rebuilt in full in `staged/`). Files already in
/// place at the right size are almost always hash-skipped; an equal-size
/// content change is covered by the buffer. Summing the whole manifest
/// instead would refuse legitimate small updates of large installs on
/// nearly-full disks.
fn staging_bytes_needed(install_dir: &Path, manifest: &Manifest) -> u64 {
    manifest
        .files
        .iter()
        .filter(|(rel, entry)| {
            safe_rel(rel).is_ok()
                && fs::metadata(long_path(&install_dir.join(rel.as_str())))
                    .map(|m| m.len() != entry.size)
                    .unwrap_or(true)
        })
        .map(|(_, entry)| entry.size)
        .sum()
}

/// Verify the install volume has enough free space before writing anything.
///
/// Peak extra space = bytes to stage + buffer, for both full and patch:
/// staging writes the reconstructed full content of every changed file (a patch
/// stages the full file, not the small blob), and commit only renames in-place.
fn check_disk_space(install_dir: &Path, manifest: &Manifest, kind: PayloadKind) -> Result<()> {
    let required = staging_bytes_needed(install_dir, manifest).saturating_add(SPACE_BUFFER);

    let available = fs4::available_space(install_dir)
        .with_context(|| format!("query free space on {}", install_dir.display()))?;

    common::log::info(format!(
        "disk space: required ~{} ({}, staged worst-case), available {} on {}",
        human_bytes(required),
        match kind {
            PayloadKind::Full => "full",
            PayloadKind::Patch => "patch",
        },
        human_bytes(available),
        install_dir.display()
    ));

    if available < required {
        common::log::error(format!(
            "insufficient disk space: need {} but only {} free",
            human_bytes(required),
            human_bytes(available)
        ));
        bail!(
            "Not enough disk space. Need about {} free on the install drive, but only {} is available.",
            human_bytes(required),
            human_bytes(available)
        );
    }
    Ok(())
}

fn human_bytes(b: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;
    const GB: u64 = MB * 1024;
    if b >= GB {
        format!("{:.2} GB", b as f64 / GB as f64)
    } else if b >= MB {
        format!("{:.1} MB", b as f64 / MB as f64)
    } else if b >= KB {
        format!("{:.1} KB", b as f64 / KB as f64)
    } else {
        format!("{} B", b)
    }
}

fn run_hdiff(old: &Path, patch: &Path, out: &Path) -> bool {
    let old_s = old.to_string_lossy().to_string();
    let patch_s = patch.to_string_lossy().to_string();
    let out_s = out.to_string_lossy().to_string();
    let mut p = HDiff::new(old_s, patch_s, out_s);
    p.apply()
}

/// BLAKE3 of the file at `path`; stops on a cancel.
fn hash_file(path: &Path, cancel: &AtomicBool) -> Result<String> {
    // Streaming read, not mmap: a flaky-disk fault must surface as a normal
    // `io::Error`, not an uncatchable in-page exception.
    let f = log_if_slow("open", path.display(), || File::open(path))
        .map_err(|e| anyhow::anyhow!("{}", io_msg("opening", path, &e)))?;
    hash_chunks(
        f,
        cancel,
        |e| anyhow::anyhow!("{}", io_msg("reading", path, &e)),
        |_| Ok(()),
    )
}

/// Reads `reader` to its end in `CHUNK_SIZE` pieces, handing each to `sink`,
/// and returns the BLAKE3 of it all. Checks `cancel` before every read, so a
/// large file never holds off a cancel until it is fully read.
fn hash_chunks(
    mut reader: impl Read,
    cancel: &AtomicBool,
    read_error: impl Fn(std::io::Error) -> anyhow::Error,
    mut sink: impl FnMut(&[u8]) -> Result<()>,
) -> Result<String> {
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; CHUNK_SIZE];
    loop {
        check_cancel(cancel)?;
        let n = reader.read(&mut buf).map_err(&read_error)?;
        if n == 0 {
            return Ok(hasher.finalize().to_hex().to_string());
        }
        hasher.update(&buf[..n]);
        sink(&buf[..n])?;
    }
}

// ---- Two-phase commit primitives --------------------------------------

/// Flat, collision-free staged/backup file name for a relative path.
fn staged_name(rel: &str) -> String {
    blake3::hash(rel.as_bytes()).to_hex().to_string()
}

fn journal_path(temp_dir: &Path) -> PathBuf {
    temp_dir.join("commit.journal")
}

/// Move with retry, to survive transient locks (AV/Explorer/indexer).
fn move_retry(src: &Path, dest: &Path) -> Result<()> {
    // Log both paths: one of them is a temp file with a hash name.
    log_if_slow(
        "move",
        format_args!("{} -> {}", src.display(), dest.display()),
        || common::utils::rename_retry(src, dest),
    )
}

/// Back up the existing file (if any) then move the staged file into place.
fn commit_one(install_dir: &Path, staged_dir: &Path, backup_dir: &Path, rel: &str) -> Result<()> {
    let dest = long_path(&install_dir.join(rel));
    let staged = long_path(&staged_dir.join(staged_name(rel)));
    if dest.exists() {
        let backup = long_path(&backup_dir.join(staged_name(rel)));
        move_retry(&dest, &backup).with_context(|| format!("backup {} before overwrite", rel))?;
    }
    move_retry(&staged, &dest).with_context(|| format!("install {}", rel))?;
    Ok(())
}

/// Back up then remove an obsolete file (so rollback can restore it).
fn backup_then_remove(install_dir: &Path, backup_dir: &Path, rel: &str) -> Result<()> {
    let dest = long_path(&install_dir.join(rel));
    if dest.exists() {
        let backup = long_path(&backup_dir.join(staged_name(rel)));
        move_retry(&dest, &backup).with_context(|| format!("backup {} before delete", rel))?;
    }
    Ok(())
}

/// Record every path the commit will touch (`A\t` add / `D\t` delete lines),
/// so an interrupted commit can be rolled back on the next launch.
fn write_journal(temp_dir: &Path, adds: &[String], deletes: &[String]) -> Result<()> {
    let content = adds
        .iter()
        .map(|r| format!("A\t{r}"))
        .chain(deletes.iter().map(|r| format!("D\t{r}")))
        .collect::<Vec<_>>()
        .join("\n");
    let jp = journal_path(temp_dir);
    let tmp = jp.with_extension("journal.tmp");
    fs::write(&tmp, content).context("write journal")?;
    fs::rename(&tmp, &jp).context("commit journal")?;
    Ok(())
}

/// Restore one add to its pre-commit state. The journal is written before any
/// file is touched, so "no backup" does NOT mean "newly added": a still-staged
/// file proves this entry was never committed and the live file must be left
/// alone. Only when the staged copy is gone (moved into place) is a
/// backup-less dest a committed new file to remove.
fn restore_add(install_dir: &Path, staged_dir: &Path, backup_dir: &Path, rel: &str) {
    let dest = long_path(&install_dir.join(rel));
    let backup = long_path(&backup_dir.join(staged_name(rel)));
    let staged = long_path(&staged_dir.join(staged_name(rel)));
    if backup.exists() {
        if let Err(e) = move_retry(&backup, &dest) {
            common::log::error(format!("rollback restore failed for {}: {e:#}", rel));
        }
    } else if !staged.exists() {
        let _ = fs::remove_file(&dest);
    }
}

/// Restore one delete: put the backup back if the delete was committed;
/// otherwise the live file was never touched.
fn restore_delete(install_dir: &Path, backup_dir: &Path, rel: &str) {
    let dest = long_path(&install_dir.join(rel));
    let backup = long_path(&backup_dir.join(staged_name(rel)));
    if backup.exists()
        && let Err(e) = move_retry(&backup, &dest)
    {
        common::log::error(format!("rollback restore failed for {}: {e:#}", rel));
    }
}

/// Roll the live install back to its pre-commit state using the backups.
fn rollback(temp_dir: &Path, install_dir: &Path, adds: &[String], deletes: &[String]) {
    let staged_dir = temp_dir.join("staged");
    let backup_dir = temp_dir.join("backup");
    for rel in adds {
        restore_add(install_dir, &staged_dir, &backup_dir, rel);
    }
    for rel in deletes {
        restore_delete(install_dir, &backup_dir, rel);
    }
    common::log::warn("rolled back to pre-install state");
}

/// On startup: if a commit journal is present, a previous run was interrupted
/// mid-commit (e.g. power loss). Roll back to the pre-install state.
fn recover_if_interrupted(temp_dir: &Path, install_dir: &Path) {
    let jp = journal_path(temp_dir);
    let Ok(content) = fs::read_to_string(&jp) else {
        return;
    };
    common::log::warn("found interrupted commit journal - rolling back");
    let staged_dir = temp_dir.join("staged");
    let backup_dir = temp_dir.join("backup");
    for line in content.lines().filter(|l| !l.trim().is_empty()) {
        let (kind, rel) = match line.split_once('\t') {
            Some(("A", r)) => ('A', r),
            Some(("D", r)) => ('D', r),
            // Legacy untyped line: restore a backup if present, never delete.
            _ => ('D', line),
        };
        // Ignore anything that wouldn't be a safe relative path.
        if safe_rel(rel).is_err() {
            continue;
        }
        match kind {
            'A' => restore_add(install_dir, &staged_dir, &backup_dir, rel),
            _ => restore_delete(install_dir, &backup_dir, rel),
        }
    }
    let _ = fs::remove_dir_all(temp_dir);
    common::log::warn("recovery complete: install rolled back to previous state");
}

/// Recorded installed version, checking the machine-wide data dir
/// (`%ProgramData%`) first, then the per-user one (`%LOCALAPPDATA%`). A
/// machine-wide install records its version under ProgramData, so a per-user-only
/// lookup would wrongly report "not installed" and refuse every patch. `None` if
/// neither holds a version. Mirrors `main::previous_install_dir`'s precedence.
fn installed_version(payload: &InstallerPayload) -> Option<String> {
    for machine in [true, false] {
        if let Some(dir) =
            common::paths::uninstall_dir_for(&payload.publisher, &payload.product_id, machine)
            && let Some(v) = read_local_version(&dir)
        {
            return Some(v);
        }
    }
    None
}

/// Extract each plugin's DLL from the payload archive into `dir` as `<name>.dll`.
fn extract_plugin_dlls_to(
    archive_bytes: &[u8],
    plugins: &[common::model::plugin_entry::PluginEntry],
    dir: &Path,
) -> Result<Vec<(common::model::plugin_entry::PluginEntry, PathBuf)>> {
    fs::create_dir_all(dir)?;
    let archive = PayloadArchive::open(archive_bytes)?;
    let mut items = Vec::with_capacity(plugins.len());
    for p in plugins {
        let buf = archive.read_entry(&p.file)?;
        let dst = dir.join(format!("{}.dll", p.name));
        fs::write(&dst, &buf)?;
        items.push((p.clone(), dst));
    }
    Ok(items)
}

/// Extract the `phase` plugins from the payload archive to `%TEMP%`, run their `up`
/// in isolated child processes, then clean up. Used for the pre-install phase.
fn run_payload_plugins(
    ctx: &InstallCtx,
    phase: common::model::plugin_phase::PluginPhase,
) -> Result<()> {
    let plugins: Vec<common::model::plugin_entry::PluginEntry> = ctx
        .payload
        .plugins
        .iter()
        .filter(|p| p.phase == phase)
        .cloned()
        .collect();
    if plugins.is_empty() {
        return Ok(());
    }
    let tmp = std::env::temp_dir().join(format!("iw-plugins-{}", std::process::id()));
    let items: Vec<_> = extract_plugin_dlls_to(ctx.archive_bytes, &plugins, &tmp)?
        .into_iter()
        .map(|(p, dst)| {
            let inputs_json = common::plugin::inputs_json_for(&ctx.plugin_inputs, &p.name);
            (p, dst, inputs_json)
        })
        .collect();
    let pctx = PluginContext::for_install(ctx.payload, &ctx.install_dir, ctx.requires_admin);
    let self_exe = std::env::current_exe()?;
    let res = common::plugin::run_each(&self_exe, &pctx, &items, "up", true);
    let _ = fs::remove_dir_all(&tmp);
    res
}

/// Extract every plugin DLL from the payload archive into a fresh temp dir, returning
/// the dir (caller removes it) and the `(entry, dll path)` pairs.
fn extract_plugins_to_temp(
    payload: &InstallerPayload,
    archive_bytes: &[u8],
) -> Result<(
    PathBuf,
    Vec<(common::model::plugin_entry::PluginEntry, PathBuf)>,
)> {
    let tmp = std::env::temp_dir().join(format!("iw-feat-{}", std::process::id()));
    let items = extract_plugin_dlls_to(archive_bytes, &payload.plugins, &tmp)?;
    Ok((tmp, items))
}

/// Prior install's recorded features, with the data dir holding them (machine
/// dir first, then per-user). Always the `previously_installed` set for cleanup
/// (which feature files a past install staged), and also the active base under
/// `Sticky`. `None` features = no prior record (fresh install).
fn read_prior_features(payload: &InstallerPayload) -> (PathBuf, Option<Vec<String>>) {
    match prior_install_info(payload) {
        Some((dir, info)) => (dir, Some(info.features)),
        None => {
            let dir =
                common::paths::uninstall_dir_for(&payload.publisher, &payload.product_id, false)
                    .unwrap_or_else(|| PathBuf::from("."));
            (dir, None)
        }
    }
}

/// This product's prior install record (parsed `installer_info.json`) and the
/// data dir holding it, checking the machine-wide dir (`%ProgramData%`) first
/// then the per-user one. `None` if never installed or no record parses.
pub(crate) fn prior_install_info(payload: &InstallerPayload) -> Option<(PathBuf, InstallInfo)> {
    prior_install_info_by_ids(&payload.publisher, &payload.product_id)
}

pub(crate) fn prior_install_info_by_ids(
    publisher: &str,
    product_id: &str,
) -> Option<(PathBuf, InstallInfo)> {
    for machine in [true, false] {
        if let Some(dir) = common::paths::uninstall_dir_for(publisher, product_id, machine)
            && let Ok(info) = InstallInfo::read(&dir)
        {
            return Some((dir, info));
        }
    }
    None
}

/// The `{ "all": [...], "active": [...] }` catalog handed to plugins so they can
/// render a pre-checked picker.
fn feature_catalog_json(all: &[String], active: &[String]) -> String {
    serde_json::json!({ "all": all, "active": active }).to_string()
}

/// Resolve the active feature packs: `base` (the seed set the caller chose per
/// the manifest's `feature_mode` — this build's defaults or the prior install's
/// set) plus each plugin's `installway_features` delta, kept to ids the build
/// declares. The plugins get the feature catalog and this
/// run's page answers (`plugin_inputs`). A query that errors is ignored, never
/// fatal. Empty when the build declares no features.
fn resolve_active_features(
    payload: &InstallerPayload,
    archive_bytes: &[u8],
    install_dir: &Path,
    data_dir: &Path,
    requires_admin: bool,
    base: &[String],
    plugin_inputs: &common::plugin::InputsByPlugin,
) -> Vec<String> {
    use common::model::feature_select::FeatureSelection;
    if payload.manifest.features.is_empty() {
        return Vec::new();
    }

    let mut deltas: Vec<FeatureSelection> = Vec::new();
    if !payload.plugins.is_empty() {
        match extract_plugins_to_temp(payload, archive_bytes) {
            Ok((tmp, items)) => {
                let mut base_ctx = PluginContext::for_install(payload, install_dir, requires_admin);
                base_ctx.data_dir = data_dir.to_string_lossy().into_owned();
                base_ctx.features_json = feature_catalog_json(&payload.manifest.features, base);
                let self_exe = std::env::current_exe().unwrap_or_default();
                for (entry, dll) in &items {
                    let inputs_json = common::plugin::inputs_json_for(plugin_inputs, &entry.name);
                    match common::plugin::query_features(
                        &self_exe,
                        &base_ctx,
                        entry,
                        dll,
                        &inputs_json,
                    ) {
                        Ok(sel) => {
                            if !sel.enable.is_empty() || !sel.disable.is_empty() {
                                common::log::info(format!(
                                    "plugin '{}' features: +{:?} -{:?}",
                                    entry.name, sel.enable, sel.disable
                                ));
                            }
                            deltas.push(sel);
                        }
                        Err(e) => common::log::warn(format!(
                            "plugin '{}' feature query failed: {e:#} (ignored)",
                            entry.name
                        )),
                    }
                }
                let _ = fs::remove_dir_all(&tmp);
            }
            Err(e) => common::log::warn(format!("feature query: extract plugins failed: {e:#}")),
        }
    }

    let known: std::collections::HashSet<&str> = payload
        .manifest
        .features
        .iter()
        .map(String::as_str)
        .collect();
    FeatureSelection::resolve(base, &deltas)
        .into_iter()
        .filter(|f| known.contains(f.as_str()))
        .collect()
}

/// Resolve the active feature packs from this run's `plugin_inputs` and reduce the
/// manifest to base + active (recording the set on the payload for `finalize`).
/// Called by every install path just before staging, once the chosen dir and the
/// wizard answers are known. No-op when the build declares no features.
pub fn resolve_and_filter(
    loaded: &mut crate::payload::LoadedPayload,
    install_dir: &Path,
    requires_admin: bool,
    plugin_inputs: &common::plugin::InputsByPlugin,
) {
    if loaded.payload.manifest.features.is_empty() {
        return;
    }
    common::log::init(common::log::log_path_installer_temp(
        &loaded.payload.product_id,
        std::process::id(),
    ));
    let (data_dir, prior) = read_prior_features(&loaded.payload);
    // The base is the "to activate" set a plugin's delta is applied on top of.
    // `Override` always seeds it from this build's declared defaults, so an
    // upgrade activates the current install's set; `Sticky` inherits the prior
    // install's set on an upgrade (build defaults on a fresh install). Either way
    // `previously_installed` stays the prior on-disk set, so a feature this run
    // drops still gets its files cleaned up.
    let defaults = &loaded.payload.manifest.default_features;
    let base = match loaded.payload.manifest.feature_mode {
        FeatureMode::Override => defaults.clone(),
        FeatureMode::Sticky => prior.clone().unwrap_or_else(|| defaults.clone()),
    };
    let previously_installed = prior.unwrap_or_default();
    let active = resolve_active_features(
        &loaded.payload,
        loaded.archive(),
        install_dir,
        &data_dir,
        requires_admin,
        &base,
        plugin_inputs,
    );
    common::log::info(format!(
        "feature packs active ({}): {:?}",
        active.len(),
        active
    ));
    apply_active_features(&mut loaded.payload.manifest, &active, &previously_installed);
    loaded.payload.active_features = active;
}

/// Reduce the manifest to base + active features. A file whose feature was
/// `previously_installed` but is no longer `active` goes to `deleted_files` (the
/// commit removes it); one that was never active is just dropped. Recomputes
/// `full_size`. No-op when the build declares no features.
fn apply_active_features(
    manifest: &mut Manifest,
    active: &[String],
    previously_installed: &[String],
) {
    if manifest.features.is_empty() {
        return;
    }
    let active: std::collections::HashSet<&str> = active.iter().map(String::as_str).collect();
    let prev: std::collections::HashSet<&str> =
        previously_installed.iter().map(String::as_str).collect();

    let mut to_delete = Vec::new();
    manifest.files.retain(|rel, e| match &e.feature {
        None => true,
        Some(f) if active.contains(f.as_str()) => true,
        Some(f) => {
            // Deactivated: schedule removal only if a prior install staged it.
            if prev.contains(f.as_str()) {
                to_delete.push(rel.clone());
            }
            false
        }
    });
    for rel in to_delete {
        if !manifest.deleted_files.contains(&rel) {
            manifest.deleted_files.push(rel);
        }
    }
    manifest.full_size = manifest.files.values().map(|e| e.size).sum();
}

/// Removes its temp dir on drop. Keeps the extracted `ui` plugin DLLs alive for
/// the duration of the wizard.
pub struct TempDirGuard(PathBuf);
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Everything the plugin-page wizard needs: the `ui = true` plugins (entry +
/// extracted DLL, in config order), the base context, and this exe's path (to
/// spawn the plugin host). The temp dir of DLLs lives as long as `tmp`.
pub struct UiPlugins {
    pub plugins: Vec<(common::model::plugin_entry::PluginEntry, PathBuf)>,
    pub base_ctx: PluginContext,
    pub self_exe: PathBuf,
    pub tmp: TempDirGuard,
}

/// Extract every `ui = true` plugin DLL from the payload to a temp dir kept alive
/// for the wizard. The wizard queries each plugin's `installway_pages` step by
/// step. `install_dir` here is the default (pages describe choices, independent of
/// the final folder — that reaches the plugin's `up` later). `None` when there are
/// no UI plugins or extraction fails.
pub fn extract_ui_plugins(
    payload: &InstallerPayload,
    install_dir: &Path,
    self_exe: &Path,
    archive_bytes: &[u8],
) -> Option<UiPlugins> {
    let ui: Vec<&common::model::plugin_entry::PluginEntry> =
        payload.plugins.iter().filter(|p| p.ui).collect();
    if ui.is_empty() {
        return None;
    }
    let dir = std::env::temp_dir().join(format!("iw-plugin-ui-{}", std::process::id()));
    if let Err(e) = fs::create_dir_all(&dir) {
        common::log::warn(format!("plugin pages: temp dir failed: {e:#}"));
        return None;
    }
    let tmp = TempDirGuard(dir.clone());
    let archive = match PayloadArchive::open(archive_bytes) {
        Ok(a) => a,
        Err(e) => {
            common::log::warn(format!("plugin pages: open payload archive failed: {e:#}"));
            return None;
        }
    };
    let mut plugins = Vec::new();
    for p in ui {
        let dst = dir.join(format!("{}.dll", p.name));
        let extracted = archive
            .read_entry(&p.file)
            .and_then(|buf| Ok(fs::write(&dst, &buf)?));
        match extracted {
            Ok(()) => plugins.push((p.clone(), dst)),
            Err(e) => {
                common::log::warn(format!("plugin '{}' pages: extract failed: {e:#}", p.name))
            }
        }
    }
    if plugins.is_empty() {
        return None;
    }
    // UI pages run in the main process before elevation is decided; they
    // describe choices and don't persist state, so the per-user data dir is
    // fine here.
    let mut base_ctx = PluginContext::for_install(payload, install_dir, false);
    // Hand the feature catalog to the pages so a plugin can pre-check the picker
    // to the base — this build's defaults (`Override`), or the prior install's set
    // on an upgrade (`Sticky`). Kept consistent with `resolve_and_filter`.
    if !payload.manifest.features.is_empty() {
        let defaults = &payload.manifest.default_features;
        let base = match payload.manifest.feature_mode {
            FeatureMode::Override => defaults.clone(),
            FeatureMode::Sticky => read_prior_features(payload)
                .1
                .unwrap_or_else(|| defaults.clone()),
        };
        base_ctx.features_json = feature_catalog_json(&payload.manifest.features, &base);
    }
    Some(UiPlugins {
        plugins,
        base_ctx,
        self_exe: self_exe.to_path_buf(),
        tmp,
    })
}

/// Read the recorded installed version from `version.json` in the data dir.
fn read_local_version(data_dir: &Path) -> Option<String> {
    let s = fs::read_to_string(data_dir.join("version.json")).ok()?;
    let v: serde_json::Value = serde_json::from_str(&s).ok()?;
    v["version"].as_str().map(|s| s.to_string())
}

fn cleanup(temp_dir: &Path) {
    common::utils::remove_dir_retry(temp_dir);
}

/// Repair passes over the invalid set before falling back to a full rollback.
const REPAIR_ATTEMPTS: usize = 2;

/// Re-stage each invalid file from the payload and move it back into place,
/// leaving the backups intact so rollback stays possible. Patch entries are
/// re-applied against the backed-up previous version; full/new files come from
/// `full/<rel>` in the archive. Stops on a cancel, like staging.
fn repair_invalid_files(ctx: &InstallCtx<'_>, temp: &TempAreas, invalid: &[String]) -> Result<()> {
    invalid
        .par_iter()
        .map_init(
            || PayloadArchive::open(ctx.archive_bytes),
            |archive, rel| -> Result<()> {
                let Some(entry) = ctx.payload.manifest.files.get(rel) else {
                    return Ok(());
                };
                let archive = archive.as_ref().map_err(|e| anyhow::anyhow!("{e:#}"))?;

                // Patch input = the backup from commit time. Absent for new
                // files, which ship in full and fall through to the archive.
                let old = long_path(&temp.backup.join(staged_name(rel)));
                let staged_path = temp.staged.join(staged_name(rel));
                let _ = fs::remove_file(&staged_path);
                // The repair shows "Repairing...", not per-file progress.
                stage_file(ctx, archive, rel, entry, &old, &staged_path, &|_| {})
                    .with_context(|| format!("re-stage {} for repair", rel))?;

                // Overwrite the corrupt file; backup left intact for rollback.
                let dest = long_path(&ctx.install_dir.join(rel));
                let staged = long_path(&staged_path);
                move_retry(&staged, &dest).with_context(|| format!("repair-install {}", rel))?;
                common::log::info(format!("repaired {}", rel));
                Ok(())
            },
        )
        .collect::<Result<Vec<()>>>()
        .map(|_| ())
}

/// Diagnostic: re-hash every installed file and report missing / corrupted
/// files. `data_dir` holds the manifest + info (per-user data dir); the actual
/// files are checked under `info.install_dir` (the app folder). Returns `Err`
/// if anything is missing or corrupt (exit code 1 for scripts).
pub fn verify_install(data_dir: &Path) -> Result<()> {
    let info = InstallInfo::read(data_dir)?;
    let manifest = Manifest::read(data_dir)?;

    let app_dir = PathBuf::from(&info.install_dir);

    let mut rels: Vec<(&String, &common::model::file_entry::FileEntry)> =
        manifest.files.iter().collect();
    rels.sort_by(|a, b| a.0.cmp(b.0));

    let mut missing = 0usize;
    let mut corrupt = 0usize;
    let mut ok = 0usize;

    for (rel, entry) in rels {
        if safe_rel(rel).is_err() {
            println!("SKIP  {} (unsafe path)", rel);
            continue;
        }
        let path = long_path(&app_dir.join(rel));
        if !path.exists() {
            println!("MISSING  {}", rel);
            missing += 1;
            continue;
        }
        match hash_file(&path, &AtomicBool::new(false)) {
            Ok(h) if h == entry.hash => ok += 1,
            Ok(_) => {
                println!("CORRUPT  {}", rel);
                corrupt += 1;
            }
            Err(e) => {
                println!("UNREADABLE  {} ({})", rel, e);
                corrupt += 1;
            }
        }
    }

    println!(
        "verify {}: {} OK, {} missing, {} corrupt (version {})",
        app_dir.display(),
        ok,
        missing,
        corrupt,
        manifest.version
    );

    if missing == 0 && corrupt == 0 {
        Ok(())
    } else {
        bail!(
            "verification failed: {} missing, {} corrupt - reinstall or repair",
            missing,
            corrupt
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn largest_first_runs_big_items_first_and_keeps_input_order() {
        let items = [3u64, 100, 1, 50, 50];
        let started = std::sync::Mutex::new(Vec::new());
        // One worker makes the processing order observable.
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap();
        let results = pool.install(|| {
            largest_first(
                &items,
                |&size| size,
                || (),
                |_, &size| {
                    started.lock().unwrap().push(size);
                    size * 2
                },
            )
        });
        assert_eq!(results, [6, 200, 2, 100, 100]);
        assert_eq!(started.into_inner().unwrap(), [100, 50, 50, 3, 1]);

        // Every item runs exactly once across the whole pool.
        let results = largest_first(
            &(0..1000u64).collect::<Vec<_>>(),
            |&n| n % 7,
            || (),
            |_, &n| n,
        );
        assert_eq!(results, (0..1000u64).collect::<Vec<_>>());
    }

    #[test]
    fn commit_validation_checks_presence_type_and_size_without_rehashing() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("ok.bin"), b"1234").unwrap();
        fs::write(dir.path().join("wrong-size.bin"), b"12").unwrap();
        fs::create_dir(dir.path().join("directory.bin")).unwrap();

        let mut manifest = Manifest::fallback("1.0", None);
        for rel in ["ok.bin", "wrong-size.bin", "directory.bin", "missing.bin"] {
            manifest.files.insert(rel.into(), feat_entry(None, 4));
        }
        let committed = manifest.files.keys().cloned().collect::<Vec<_>>();
        let mut invalid =
            invalid_committed_files(dir.path(), &manifest, &committed, &AtomicBool::new(false));
        invalid.sort();

        assert_eq!(invalid, ["directory.bin", "missing.bin", "wrong-size.bin"]);
    }

    #[test]
    fn commit_validation_honours_cancellation() {
        let mut manifest = Manifest::fallback("1.0", None);
        manifest
            .files
            .insert("missing.bin".into(), feat_entry(None, 1));

        assert!(
            invalid_committed_files(
                Path::new("unused"),
                &manifest,
                &["missing.bin".into()],
                &AtomicBool::new(true),
            )
            .is_empty()
        );
    }

    #[test]
    fn dirs_to_create_lists_only_missing_dirs() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        let existing = root.join("existing");
        fs::create_dir_all(existing.join("bin")).unwrap();
        let mut m = Manifest::fallback("1.0", None);
        for f in ["app.exe", "bin/a.dll", "data/x/y.txt"] {
            m.files.insert(f.to_string(), feat_entry(None, 1));
        }

        // Pre-existing install dir: only the payload folders not on disk yet.
        assert_eq!(
            dirs_to_create(&existing, &m),
            vec![existing.join("data"), existing.join(r"data\x")]
        );

        // Fresh nested dir: every missing ancestor, and all payload folders.
        let fresh = root.join("Acme").join("MyApp");
        assert_eq!(
            dirs_to_create(&fresh, &m),
            vec![
                root.join("Acme"),
                fresh.clone(),
                fresh.join("bin"),
                fresh.join("data"),
                fresh.join(r"data\x"),
            ]
        );
    }

    #[test]
    fn check_writable_dry_run_leaves_no_folder_behind() {
        let d = tempfile::tempdir().unwrap();
        let target = d.path().join("a").join("b");
        check_writable_dry_run(&target).unwrap();
        assert!(!d.path().join("a").exists());
        // An existing folder is left in place.
        check_writable_dry_run(d.path()).unwrap();
        assert!(d.path().exists());
    }

    #[test]
    fn safe_rel_accepts_and_rejects() {
        assert!(safe_rel("bin/app.exe").is_ok());
        assert!(safe_rel("a/b/c.txt").is_ok());
        assert!(safe_rel("").is_err());
        assert!(safe_rel("../x").is_err());
        assert!(safe_rel("a/../b").is_err());
        assert!(safe_rel("/abs").is_err());
        assert!(safe_rel("C:/x").is_err());
    }

    #[test]
    fn human_bytes_units() {
        assert_eq!(human_bytes(0), "0 B");
        assert_eq!(human_bytes(1024), "1.0 KB");
        assert!(human_bytes(1024 * 1024).ends_with("MB"));
        assert!(human_bytes(2 * 1024 * 1024 * 1024).ends_with("GB"));
    }

    #[test]
    fn io_msg_flags_disk_full() {
        let full = std::io::Error::from_raw_os_error(112);
        assert!(io_msg("writing", Path::new("x"), &full).contains("disk"));
        let other = std::io::Error::other("boom");
        assert!(io_msg("writing", Path::new("x"), &other).contains("Failed"));
    }

    #[test]
    fn staged_name_is_stable_and_distinct() {
        assert_eq!(staged_name("a/b.txt"), staged_name("a/b.txt"));
        assert_ne!(staged_name("a"), staged_name("b"));
    }

    // No warning below the threshold; at the threshold, the full message.
    #[test]
    fn slow_call_warning_starts_at_the_threshold() {
        let quick = SLOW_FILE_CALL - Duration::from_millis(1);
        assert_eq!(slow_call_warning("close", &"a.zip", quick), None);
        assert_eq!(
            slow_call_warning("close", &"a.zip", SLOW_FILE_CALL).as_deref(),
            Some("slow close of a.zip: 5.0s, likely an antivirus scan")
        );
    }

    // Power-loss recovery: a commit interrupted with a journal present must
    // roll back to the pre-install state on the next launch.
    #[test]
    fn recover_rolls_back_from_journal() {
        let base = tempfile::tempdir().unwrap();
        let app = base.path().join("app");
        let temp = app.join(".installer_tmp");
        let backup = temp.join("backup");
        fs::create_dir_all(&backup).unwrap();

        // foo.txt: an existing file that was overwritten -> backup holds the old.
        fs::write(app.join("foo.txt"), b"NEW").unwrap();
        fs::write(backup.join(staged_name("foo.txt")), b"OLD").unwrap();
        // bar.txt: a brand-new file (no backup, staged copy moved) -> removed.
        fs::write(app.join("bar.txt"), b"NEWBAR").unwrap();

        fs::write(journal_path(&temp), "A\tfoo.txt\nA\tbar.txt\n").unwrap();

        recover_if_interrupted(&temp, &app);

        assert_eq!(fs::read(app.join("foo.txt")).unwrap(), b"OLD"); // restored
        assert!(!app.join("bar.txt").exists()); // new file removed
        assert!(!temp.exists()); // temp cleaned
    }

    // Interrupted BEFORE the commit reached a file: its staged copy still
    // exists and no backup was made. The live file must survive recovery.
    #[test]
    fn recover_keeps_live_files_not_yet_committed() {
        let base = tempfile::tempdir().unwrap();
        let app = base.path().join("app");
        let temp = app.join(".installer_tmp");
        fs::create_dir_all(temp.join("backup")).unwrap();
        fs::create_dir_all(temp.join("staged")).unwrap();

        // upd.txt: journaled add, never committed (staged still present).
        fs::write(app.join("upd.txt"), b"LIVE").unwrap();
        fs::write(temp.join("staged").join(staged_name("upd.txt")), b"NEXT").unwrap();
        // gone.txt: journaled delete, never reached (no backup).
        fs::write(app.join("gone.txt"), b"KEEP").unwrap();

        fs::write(journal_path(&temp), "A\tupd.txt\nD\tgone.txt\n").unwrap();

        recover_if_interrupted(&temp, &app);

        assert_eq!(fs::read(app.join("upd.txt")).unwrap(), b"LIVE");
        assert_eq!(fs::read(app.join("gone.txt")).unwrap(), b"KEEP");
        assert!(!temp.exists());
    }

    // Legacy untyped journal lines: restore backups, never delete.
    #[test]
    fn recover_legacy_journal_never_deletes() {
        let base = tempfile::tempdir().unwrap();
        let app = base.path().join("app");
        let temp = app.join(".installer_tmp");
        let backup = temp.join("backup");
        fs::create_dir_all(&backup).unwrap();

        fs::write(app.join("a.txt"), b"NEW").unwrap();
        fs::write(backup.join(staged_name("a.txt")), b"OLD").unwrap();
        fs::write(app.join("b.txt"), b"LIVE").unwrap();

        fs::write(journal_path(&temp), "a.txt\nb.txt\n").unwrap();

        recover_if_interrupted(&temp, &app);

        assert_eq!(fs::read(app.join("a.txt")).unwrap(), b"OLD");
        assert_eq!(fs::read(app.join("b.txt")).unwrap(), b"LIVE");
    }

    // A file with invalid post-commit metadata is rewritten from the payload
    // instead of triggering a rollback.
    #[test]
    fn repair_rewrites_invalid_file_from_payload() {
        let base = tempfile::tempdir().unwrap();
        let app = base.path().join("app");
        let good: &[u8] = b"GOOD-CONTENT";
        let files: &[(&str, &[u8])] = &[("foo.txt", good)];
        let payload = full_payload(files);
        let payload_bytes = payload_with(files);
        let ctx = ctx_for(&app, &payload, &payload_bytes);
        let temp = TempAreas::prepare(&app).unwrap();

        // Committed file landed corrupt; manifest expects the good content.
        fs::write(app.join("foo.txt"), b"CORRUPTED").unwrap();
        let manifest = &payload.manifest;
        let invalid = invalid_committed_files(&app, manifest, &["foo.txt".into()], &ctx.cancel);
        assert_eq!(invalid, vec!["foo.txt".to_string()]);

        repair_invalid_files(&ctx, &temp, &invalid).unwrap();

        assert!(invalid_committed_files(&app, manifest, &invalid, &ctx.cancel).is_empty());
        assert_eq!(fs::read(app.join("foo.txt")).unwrap(), good);
    }

    fn bytes_hash(b: &[u8]) -> String {
        blake3::hash(b).to_hex().to_string()
    }

    use common::model::file_entry::FileEntry;

    fn feat_entry(feature: Option<&str>, size: u64) -> FileEntry {
        FileEntry {
            hash: "h".into(),
            size,
            patch: None,
            feature: feature.map(str::to_string),
        }
    }

    fn feat_manifest(entries: &[(&str, Option<&str>, u64)], features: &[&str]) -> Manifest {
        let mut files = std::collections::HashMap::new();
        for (rel, feature, size) in entries {
            files.insert((*rel).to_string(), feat_entry(*feature, *size));
        }
        let full_size = entries.iter().map(|(_, _, s)| *s).sum();
        Manifest {
            version: "1".into(),
            exe: None,
            files,
            deleted_files: Vec::new(),
            full_size,
            total_patch_size: 0,
            features: features.iter().map(|s| s.to_string()).collect(),
            default_features: Vec::new(),
            feature_mode: Default::default(),
        }
    }

    // Keeps base files (no feature) + files of active features, drops the rest,
    // and recomputes full_size from what remains.
    #[test]
    fn apply_active_features_keeps_base_and_active() {
        let mut m = feat_manifest(
            &[
                ("base.exe", None, 10),
                ("D1/a.dat", Some("D1"), 20),
                ("D2/b.dat", Some("D2"), 40),
            ],
            &["D1", "D2"],
        );

        // Fresh install (nothing previously installed) activating only D1.
        apply_active_features(&mut m, &["D1".to_string()], &[]);

        assert!(m.files.contains_key("base.exe")); // base always kept
        assert!(m.files.contains_key("D1/a.dat")); // active feature kept
        assert!(!m.files.contains_key("D2/b.dat")); // inactive dropped
        assert_eq!(m.full_size, 30); // 10 + 20, recomputed
        // D2 was never installed, so it is not scheduled for deletion.
        assert!(m.deleted_files.is_empty());
    }

    // Deactivating a previously-installed feature schedules its files for
    // deletion (so the commit removes them); a never-installed feature does not.
    #[test]
    fn apply_active_features_deletes_deactivated() {
        let mut m = feat_manifest(
            &[
                ("base.exe", None, 10),
                ("D1/a.dat", Some("D1"), 20),
                ("D2/b.dat", Some("D2"), 40),
            ],
            &["D1", "D2"],
        );

        // D1 was installed before; this run drops it (and D2 was never active).
        apply_active_features(&mut m, &[], &["D1".to_string()]);

        assert!(m.files.contains_key("base.exe"));
        assert!(!m.files.contains_key("D1/a.dat"));
        assert!(!m.files.contains_key("D2/b.dat"));
        assert_eq!(m.deleted_files, vec!["D1/a.dat".to_string()]); // only the previously-installed one
        assert_eq!(m.full_size, 10);
    }

    // Re-running with the same active set neither drops nor deletes anything.
    #[test]
    fn apply_active_features_stable_on_reinstall() {
        let mut m = feat_manifest(
            &[("base.exe", None, 10), ("D1/a.dat", Some("D1"), 20)],
            &["D1"],
        );
        apply_active_features(&mut m, &["D1".to_string()], &["D1".to_string()]);
        assert!(m.files.contains_key("D1/a.dat"));
        assert!(m.deleted_files.is_empty());
    }

    // Files already present at the right size are excluded from the disk
    // space estimate; missing or size-changed ones count in full.
    #[test]
    fn staging_bytes_skips_files_already_in_place() {
        let d = tempfile::tempdir().unwrap();
        let app = d.path();
        fs::write(app.join("same.bin"), vec![0u8; 10]).unwrap();
        fs::write(app.join("changed.bin"), vec![0u8; 3]).unwrap();

        let m = feat_manifest(
            &[
                ("same.bin", None, 10),
                ("changed.bin", None, 20),
                ("new.bin", None, 40),
            ],
            &[],
        );
        assert_eq!(staging_bytes_needed(app, &m), 60);
    }

    // A manifest with no declared features is left untouched (back-compat).
    #[test]
    fn apply_active_features_noop_without_features() {
        let mut m = feat_manifest(&[("a.txt", None, 5)], &[]);
        apply_active_features(&mut m, &[], &[]);
        assert_eq!(m.files.len(), 1);
        assert!(m.deleted_files.is_empty());
    }

    // ---- install() characterisation ------------------------------------
    //
    // These pin the observable behaviour of the `install` orchestrator itself
    // (files on disk, error text, progress callbacks, temp-dir cleanup) so it
    // can be restructured without changing what callers see. They deliberately
    // use `PayloadKind::Full`, which skips the installed-version lookup and so
    // never reads the real per-user data dir.

    type ProgressLog = Arc<std::sync::Mutex<Vec<(u64, u64, String)>>>;

    fn progress_recorder() -> (ProgressLog, common::ProgressFn) {
        let log: ProgressLog = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = log.clone();
        let f: common::ProgressFn = Arc::new(move |done, total, msg: &str| {
            sink.lock().unwrap().push((done, total, msg.to_string()));
        });
        (log, f)
    }

    fn messages(log: &ProgressLog) -> Vec<String> {
        log.lock()
            .unwrap()
            .iter()
            .map(|(_, _, m)| m.clone())
            .collect()
    }

    /// Payload archive holding `full/<rel>` for each file, the way `stage_file`
    /// reads it back.
    fn payload_with(files: &[(&str, &[u8])]) -> Vec<u8> {
        let names: Vec<String> = files
            .iter()
            .map(|(rel, _)| format!("{FULL_PREFIX}{rel}"))
            .collect();
        let entries: Vec<(&str, &[u8])> = names
            .iter()
            .zip(files)
            .map(|(name, (_, content))| (name.as_str(), *content))
            .collect();
        crate::archive::tests::payload_with(&entries)
    }

    /// A minimal Full payload whose manifest matches `files` exactly: no
    /// plugins, no purge, no force-reinstall.
    fn full_payload(files: &[(&str, &[u8])]) -> InstallerPayload {
        let mut m = feat_manifest(&[], &[]);
        for (rel, content) in files {
            m.files.insert(
                (*rel).to_string(),
                FileEntry {
                    hash: bytes_hash(content),
                    size: content.len() as u64,
                    patch: None,
                    feature: None,
                },
            );
        }
        m.full_size = files.iter().map(|(_, c)| c.len() as u64).sum();
        InstallerPayload {
            kind: PayloadKind::Full,
            from_version: None,
            manifest: m,
            force_reinstall: false,
            purge_unknown_files: false,
            associations: Vec::new(),
            shortcuts: Vec::new(),
            registry: Vec::new(),
            plugins: Vec::new(),
            ..Default::default()
        }
    }

    /// A Full payload of one file, `big.bin`, spanning three read chunks.
    fn big_file_payload() -> (InstallerPayload, Vec<u8>) {
        let big = vec![7u8; 3 * CHUNK_SIZE];
        let files: &[(&str, &[u8])] = &[("big.bin", &big)];
        (full_payload(files), payload_with(files))
    }

    /// A per-user, headless, English context that is never cancelled and
    /// reports nowhere; tests override the fields they exercise.
    fn ctx_for<'a>(
        dir: &Path,
        payload: &'a InstallerPayload,
        payload_bytes: &'a [u8],
    ) -> InstallCtx<'a> {
        InstallCtx {
            install_dir: dir.to_path_buf(),
            payload,
            archive_bytes: payload_bytes,
            cancel: Arc::new(AtomicBool::new(false)),
            on_progress: Arc::new(|_, _, _: &str| {}),
            plugin_inputs: Default::default(),
            requires_admin: false,
            hwnd_parent: 0,
            translator: common::i18n::Translator::for_lang("en"),
        }
    }

    fn run_install(
        dir: &Path,
        payload: &InstallerPayload,
        payload_bytes: &[u8],
        cancel: Arc<AtomicBool>,
        on_progress: common::ProgressFn,
    ) -> Result<Installed> {
        install(&InstallCtx {
            cancel,
            on_progress,
            ..ctx_for(dir, payload, payload_bytes)
        })
    }

    /// `Result::unwrap_err` needs `T: Debug`, and `Installed` holds a raw
    /// Win32 `HANDLE`; unwrap the error side by hand instead.
    fn expect_err(r: Result<Installed>) -> anyhow::Error {
        match r {
            Ok(_) => panic!("expected the install to fail, but it succeeded"),
            Err(e) => e,
        }
    }

    /// Run with a throwaway recorder, for tests that do not assert on progress.
    fn install_quiet(
        dir: &Path,
        payload: &InstallerPayload,
        payload_bytes: &[u8],
    ) -> Result<Installed> {
        let (_log, prog) = progress_recorder();
        run_install(
            dir,
            payload,
            payload_bytes,
            Arc::new(AtomicBool::new(false)),
            prog,
        )
    }

    // A fresh full install writes every manifest file with the exact payload
    // bytes, removes the staging dir, and ends on a full-progress "Done".
    #[test]
    fn install_fresh_writes_files_and_cleans_temp() {
        let d = tempfile::tempdir().unwrap();
        let app = d.path().join("app");
        let files: &[(&str, &[u8])] = &[("bin/app.exe", b"EXE-BYTES"), ("data/readme.txt", b"HI")];
        let payload = full_payload(files);
        let payload_bytes = payload_with(files);

        let (log, prog) = progress_recorder();
        let lock = run_install(
            &app,
            &payload,
            &payload_bytes,
            Arc::new(AtomicBool::new(false)),
            prog,
        )
        .unwrap();
        drop(lock);

        assert_eq!(fs::read(app.join("bin/app.exe")).unwrap(), b"EXE-BYTES");
        assert_eq!(fs::read(app.join("data/readme.txt")).unwrap(), b"HI");
        assert!(!app.join(".installer_tmp").exists());

        let total: u64 = payload.manifest.files.values().map(|e| e.size).sum();
        assert_eq!(
            log.lock().unwrap().last().unwrap(),
            &(total, total, "Done".to_string())
        );
    }

    // Re-running over an identical install hash-skips every file, so the commit
    // phase is never entered: no "Finalizing..." / "Verifying..." progress.
    #[test]
    fn install_up_to_date_skips_commit_phase() {
        let d = tempfile::tempdir().unwrap();
        let app = d.path().join("app");
        let files: &[(&str, &[u8])] = &[("a.txt", b"SAME")];
        let payload = full_payload(files);
        let payload_bytes = payload_with(files);

        drop(install_quiet(&app, &payload, &payload_bytes).unwrap());

        let (log, prog) = progress_recorder();
        let lock = run_install(
            &app,
            &payload,
            &payload_bytes,
            Arc::new(AtomicBool::new(false)),
            prog,
        )
        .unwrap();
        drop(lock);

        let msgs = messages(&log);
        assert!(!msgs.iter().any(|m| m == "Finalizing..."));
        assert!(!msgs.iter().any(|m| m == "Verifying..."));
        assert_eq!(fs::read(app.join("a.txt")).unwrap(), b"SAME");
    }

    // `deleted_files` entries present on disk are removed; unsafe entries are
    // skipped rather than failing the install.
    #[test]
    fn install_removes_deleted_files_and_skips_unsafe_ones() {
        let d = tempfile::tempdir().unwrap();
        let app = d.path().join("app");
        fs::create_dir_all(&app).unwrap();
        fs::write(app.join("old.txt"), b"OLD").unwrap();

        let files: &[(&str, &[u8])] = &[("new.txt", b"NEW")];
        let mut payload = full_payload(files);
        payload.manifest.deleted_files = vec!["old.txt".into(), "../escape.txt".into()];
        let payload_bytes = payload_with(files);

        drop(install_quiet(&app, &payload, &payload_bytes).unwrap());

        assert!(!app.join("old.txt").exists());
        assert_eq!(fs::read(app.join("new.txt")).unwrap(), b"NEW");
    }

    // An unknown leftover file survives by default and is purged only when the
    // Full payload opts in via `purge_unknown_files`.
    #[test]
    fn install_purges_unknown_files_only_when_opted_in() {
        let files: &[(&str, &[u8])] = &[("keep.txt", b"K")];
        let payload_bytes = payload_with(files);

        let d = tempfile::tempdir().unwrap();
        let app = d.path().join("app");
        fs::create_dir_all(&app).unwrap();
        fs::write(app.join("stray.txt"), b"S").unwrap();
        drop(install_quiet(&app, &full_payload(files), &payload_bytes).unwrap());
        assert!(app.join("stray.txt").exists(), "not purged by default");

        let d2 = tempfile::tempdir().unwrap();
        let app2 = d2.path().join("app");
        fs::create_dir_all(&app2).unwrap();
        fs::write(app2.join("stray.txt"), b"S").unwrap();
        let mut purging = full_payload(files);
        purging.purge_unknown_files = true;
        drop(install_quiet(&app2, &purging, &payload_bytes).unwrap());
        assert!(!app2.join("stray.txt").exists(), "purged when opted in");
    }

    // A manifest deletion is still on disk when the purge scan runs, so the
    // scan sees it too. It must be scheduled once, and manifest deletions must
    // still come before purged orphans.
    #[test]
    fn install_purge_does_not_double_schedule_manifest_deletions() {
        let d = tempfile::tempdir().unwrap();
        let app = d.path().join("app");
        fs::create_dir_all(&app).unwrap();
        fs::write(app.join("old.txt"), b"OLD").unwrap();
        fs::write(app.join("stray.txt"), b"S").unwrap();

        let files: &[(&str, &[u8])] = &[("keep.txt", b"K")];
        let mut payload = full_payload(files);
        payload.purge_unknown_files = true;
        payload.manifest.deleted_files = vec!["old.txt".into()];

        let plan = plan_deletions(&ctx_for(&app, &payload, &payload_with(files)));

        // Manifest deletion first, then the orphan - and "old.txt" only once.
        assert_eq!(plan, vec!["old.txt".to_string(), "stray.txt".to_string()]);
    }

    // The purge skips our scratch directory by path component, not by string
    // prefix: files under `.installer_tmp/` are ours and must survive, but an
    // app file merely *named* `.installer_tmp_data.bin` is a real orphan.
    #[test]
    fn install_purge_skips_temp_dir_but_not_lookalike_names() {
        let d = tempfile::tempdir().unwrap();
        let app = d.path().join("app");
        fs::create_dir_all(app.join(TEMP_DIR_NAME).join("staged")).unwrap();
        fs::write(app.join(TEMP_DIR_NAME).join("staged").join("abc"), b"S").unwrap();
        fs::write(app.join(".installer_tmp_data.bin"), b"D").unwrap();
        fs::write(app.join("stray.txt"), b"S").unwrap();

        let files: &[(&str, &[u8])] = &[("keep.txt", b"K")];
        let mut payload = full_payload(files);
        payload.purge_unknown_files = true;

        let plan = plan_deletions(&ctx_for(&app, &payload, &payload_with(files)));

        assert!(
            plan.contains(&".installer_tmp_data.bin".to_string()),
            "a lookalike name is an orphan, not our scratch dir: {plan:?}"
        );
        assert!(
            !plan.iter().any(|r| r.starts_with(".installer_tmp/")),
            "our own staging must never be scheduled for deletion: {plan:?}"
        );
        assert!(plan.contains(&"stray.txt".to_string()), "{plan:?}");
    }

    // A manifest path that could escape the install dir aborts staging before
    // anything is committed, and the staging dir is cleaned up.
    #[test]
    fn install_rejects_unsafe_manifest_path() {
        let d = tempfile::tempdir().unwrap();
        let app = d.path().join("app");
        let files: &[(&str, &[u8])] = &[("../escape.txt", b"BAD")];
        let payload = full_payload(files);
        // PakLib refuses to even write such an entry; the manifest check must
        // reject the path before the archive is consulted.
        let payload_bytes = payload_with(&[]);

        let err = expect_err(install_quiet(&app, &payload, &payload_bytes));
        assert!(format!("{err:#}").contains("unsafe path component in manifest"));
        assert!(!app.join(".installer_tmp").exists());
    }

    // Archive content that does not match the manifest hash fails the install and
    // leaves nothing committed.
    #[test]
    fn install_fails_on_archive_manifest_hash_mismatch() {
        let d = tempfile::tempdir().unwrap();
        let app = d.path().join("app");
        let payload = full_payload(&[("a.txt", b"EXPECTED")]);
        let payload_bytes = payload_with(&[("a.txt", b"DIFFERENT")]);

        let err = expect_err(install_quiet(&app, &payload, &payload_bytes));
        assert!(format!("{err:#}").contains("hash mismatch for a.txt"));
        assert!(!app.join("a.txt").exists());
        assert!(!app.join(".installer_tmp").exists());
    }

    // A patch payload with no `from_version` is refused up front.
    #[test]
    fn install_patch_without_from_version_errors() {
        let d = tempfile::tempdir().unwrap();
        let app = d.path().join("app");
        let mut payload = full_payload(&[("a.txt", b"A")]);
        payload.kind = PayloadKind::Patch;
        payload.from_version = None;
        let payload_bytes = payload_with(&[("a.txt", b"A")]);

        let err = expect_err(install_quiet(&app, &payload, &payload_bytes));
        assert!(format!("{err:#}").contains("patch payload missing from_version"));
    }

    // A cancel that is already set when `install` is entered is noticed by the
    // close-running-processes step, which words it "Installation cancelled." -
    // NOT the "cancelled by user" the staging and commit loops use. Nothing is
    // written and no staging dir is left behind.
    #[test]
    fn install_cancelled_before_staging_reports_process_stage_message() {
        let d = tempfile::tempdir().unwrap();
        let app = d.path().join("app");
        let files: &[(&str, &[u8])] = &[("a.txt", b"NEW")];
        let payload = full_payload(files);
        let payload_bytes = payload_with(files);

        let (_log, prog) = progress_recorder();
        let err = expect_err(run_install(
            &app,
            &payload,
            &payload_bytes,
            Arc::new(AtomicBool::new(true)),
            prog,
        ));

        assert!(format!("{err:#}").contains("Installation cancelled."));
        assert!(!app.join("a.txt").exists());
        assert!(!app.join(".installer_tmp").exists());
    }

    // A patch aimed at a version that is not installed is refused before
    // anything is touched, and must surface as a *downcastable* VersionMismatch
    // - `main` and `analytics` both key off the concrete type for their exit
    // code, so no wrapping context may be added on the way out of `install`.
    #[test]
    fn install_patch_version_mismatch_stays_downcastable() {
        let d = tempfile::tempdir().unwrap();
        let app = d.path().join("app");
        let mut payload = full_payload(&[("a.txt", b"A")]);
        payload.kind = PayloadKind::Patch;
        payload.from_version = Some("1.0".into());
        // A product id that is not installed, so the lookup finds no version.
        payload.product_id = format!("installway-not-installed-{}", std::process::id());
        let payload_bytes = payload_with(&[("a.txt", b"A")]);

        let err = expect_err(install_quiet(&app, &payload, &payload_bytes));

        let mismatch = err
            .downcast_ref::<VersionMismatch>()
            .expect("VersionMismatch must survive as a typed error");
        assert_eq!(mismatch.expected_from, "1.0");
        assert_eq!(mismatch.found, "");
        assert_eq!(mismatch.to_version, payload.to_version);
        // "no version" wording for an absent install.
        assert!(err.to_string().contains("no version"), "{err}");
    }

    // Cancelling once the commit has begun (tripped from the progress callback)
    // aborts in the commit loop: the error is "cancelled by user" wrapped in the
    // rollback context, the previous file content survives, and temp is cleared.
    #[test]
    fn install_cancelled_during_commit_rolls_back() {
        let d = tempfile::tempdir().unwrap();
        let app = d.path().join("app");
        fs::create_dir_all(&app).unwrap();
        fs::write(app.join("a.txt"), b"OLD").unwrap();

        let files: &[(&str, &[u8])] = &[("a.txt", b"NEW")];
        let payload = full_payload(files);
        let payload_bytes = payload_with(files);

        // The commit opens with the "Finalizing..." tick, so tripping the flag
        // there lands deterministically in the commit loop's cancel check.
        let cancel = Arc::new(AtomicBool::new(false));
        let trip = cancel.clone();
        let prog: common::ProgressFn = Arc::new(move |_, _, name: &str| {
            if name == "Finalizing..." {
                trip.store(true, Ordering::Relaxed);
            }
        });

        let err = expect_err(run_install(&app, &payload, &payload_bytes, cancel, prog));

        let text = format!("{err:#}");
        assert!(text.contains("cancelled by user"), "{text}");
        assert!(
            text.contains("install failed and was rolled back"),
            "{text}"
        );
        assert_eq!(fs::read(app.join("a.txt")).unwrap(), b"OLD");
        assert!(!app.join(".installer_tmp").exists());
    }

    // A cancel raised while a large file is being staged stops it before the
    // file is finished: nothing was committed, so the error carries no rollback,
    // the live file keeps its content, and temp is cleared.
    #[test]
    fn install_cancelled_mid_file_stops_staging() {
        let d = tempfile::tempdir().unwrap();
        let app = d.path().join("app");
        fs::create_dir_all(&app).unwrap();
        fs::write(app.join("big.bin"), b"OLD").unwrap();
        let (payload, payload_bytes) = big_file_payload();

        // Progress only passes zero bytes once big.bin's first chunk is copied.
        let cancel = Arc::new(AtomicBool::new(false));
        let trip = cancel.clone();
        let prog: common::ProgressFn = Arc::new(move |done, _, _: &str| {
            if done > 0 {
                trip.store(true, Ordering::Relaxed);
            }
        });

        let err = expect_err(run_install(&app, &payload, &payload_bytes, cancel, prog));

        let text = format!("{err:#}");
        assert!(text.contains("cancelled by user"), "{text}");
        assert!(!text.contains("rolled back"), "{text}");
        assert_eq!(fs::read(app.join("big.bin")).unwrap(), b"OLD");
        assert!(!app.join(".installer_tmp").exists());
    }

    // A multi-chunk file moves the progress bar while it is staged, not only
    // once it is complete, and the run still ends on exactly the total.
    #[test]
    fn install_reports_progress_within_a_large_file() {
        let d = tempfile::tempdir().unwrap();
        let app = d.path().join("app");
        let (payload, payload_bytes) = big_file_payload();

        let (log, prog) = progress_recorder();
        let lock = run_install(
            &app,
            &payload,
            &payload_bytes,
            Arc::new(AtomicBool::new(false)),
            prog,
        )
        .unwrap();
        drop(lock);

        let size = payload.manifest.full_size;
        let log = log.lock().unwrap();
        let partial = log
            .iter()
            .filter(|(done, _, name)| name == "big.bin" && *done > 0 && *done < size)
            .count();
        assert!(partial >= 2, "expected mid-file progress, got {log:?}");
        assert_eq!(log.last().unwrap(), &(size, size, "Done".to_string()));
    }

    // The per-install-dir lock is single-instance: a second concurrent install
    // for the same folder is refused while the first lock is alive.
    #[test]
    fn install_refuses_second_concurrent_run() {
        let d = tempfile::tempdir().unwrap();
        let app = d.path().join("app");
        let files: &[(&str, &[u8])] = &[("a.txt", b"A")];
        let payload = full_payload(files);
        let payload_bytes = payload_with(files);

        let held = install_quiet(&app, &payload, &payload_bytes).unwrap();
        let err = expect_err(install_quiet(&app, &payload, &payload_bytes));
        assert!(format!("{err:#}").contains("already in progress"));
        drop(held);

        // Released: a later run succeeds again.
        drop(install_quiet(&app, &payload, &payload_bytes).unwrap());
    }

    // An empty manifest is a valid no-op install: it still succeeds and reports
    // a final "Done" at zero bytes.
    #[test]
    fn install_empty_manifest_is_a_successful_noop() {
        let d = tempfile::tempdir().unwrap();
        let app = d.path().join("app");
        let payload = full_payload(&[]);
        let payload_bytes = payload_with(&[]);

        let (log, prog) = progress_recorder();
        let lock = run_install(
            &app,
            &payload,
            &payload_bytes,
            Arc::new(AtomicBool::new(false)),
            prog,
        )
        .unwrap();
        drop(lock);

        assert_eq!(
            log.lock().unwrap().last().unwrap(),
            &(0, 0, "Done".to_string())
        );
        assert!(!app.join(".installer_tmp").exists());
    }
}
