//! Instant live module lifecycle (install, clean overwrite, immediate uninstall) without reboot
//! for userspace modules that do not mount system partitions or require early-boot hooks.

use crate::{
    assets, defs, metamodule,
    module::{ScriptWait, exec_script_with, read_module_prop},
    restorecon::restore_syscon,
    sepolicy,
    utils::{ensure_dir_exists, ensure_file_exists, is_safe_mode, switch_mnt_ns},
};

use anyhow::{Context, Result};
use log::{info, warn};

use std::{
    fs::{remove_dir_all, remove_file, rename},
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

const MOUNT_PARTITIONS: &[&str] = &["system", "vendor", "product", "system_ext", "odm"];
const LIVE_START_SCRIPTS: &[&str] = &["service.sh", "boot-completed.sh"];

fn has_partition_mounts(dir: &Path) -> bool {
    if dir.join("skip_mount").exists() {
        return false;
    }
    MOUNT_PARTITIONS.iter().any(|p| dir.join(p).is_dir())
}

/// Returns true if the module requires a reboot (partition mounts, zygisk, early-boot hooks, or metamodule).
pub fn needs_reboot(dir: &Path, is_metamodule: bool) -> bool {
    if is_metamodule {
        return true;
    }
    if has_partition_mounts(dir) {
        return true;
    }
    if dir.join("zygisk").is_dir() {
        return true;
    }
    if dir.join(defs::MODULE_INIT_RC_DIR).is_dir() {
        return true;
    }
    if dir.join("post-fs-data.sh").is_file() {
        return true;
    }
    false
}

fn stash_to_trash(live_dir: &Path, module_id: &str) -> Result<PathBuf> {
    ensure_dir_exists(defs::HOT_INSTALL_TRASH_DIR)?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let target = Path::new(defs::HOT_INSTALL_TRASH_DIR).join(format!("{module_id}.{nanos}"));
    rename(live_dir, &target).with_context(|| format!("Failed to move {}", live_dir.display()))?;
    Ok(target)
}

fn remove_dir_async_or_sync(path: &Path) {
    if remove_dir_all(path).is_ok() {
        return;
    }
    let _ = Command::new(assets::BUSYBOX_PATH)
        .args(["rm", "-rf"])
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

fn run_live_script(script_path: &Path, extra_env: Option<(&str, &str)>) {
    if !script_path.is_file() {
        return;
    }
    let deadline = Instant::now() + defs::HOT_INSTALL_SCRIPT_TIMEOUT;
    let result = exec_script_with(script_path, ScriptWait::Until(deadline), |command| {
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .env("KSU_LIVE_INSTALL", "1");
        if let Some((k, v)) = extra_env {
            command.env(k, v);
        }
        unsafe {
            command.pre_exec(|| {
                libc::signal(libc::SIGPIPE, libc::SIG_IGN);
                Ok(())
            });
        }
    });
    if let Err(e) = result {
        warn!("Live script {} failed: {e:#}", script_path.display());
        println!("! Warning: {} failed: {e:#}", script_path.display());
    }
}

/// Apply a freshly staged module immediately without reboot if it is userspace-only.
/// For overwrites, cleanly stops the previous version via its uninstall.sh, swaps atomically,
/// and starts the new module's service.sh / boot-completed.sh as on first boot.
/// Returns true if applied live, or false to fall back to standard reboot-on-update flow.
pub fn try_live_install(module_id: &str, is_metamodule: bool) -> bool {
    if is_safe_mode() {
        println!("- Safe mode active: reboot to apply module");
        return false;
    }

    let staged_dir = Path::new(defs::MODULE_UPDATE_DIR).join(module_id);
    let live_dir = Path::new(defs::MODULE_DIR).join(module_id);

    if needs_reboot(&staged_dir, is_metamodule) {
        println!("- Module mounts partitions or uses early-boot hooks: reboot required");
        return false;
    }

    let is_overwrite = live_dir.exists();
    let mut was_disabled = false;
    let mut stashed: Option<PathBuf> = None;

    if is_overwrite {
        let old_is_meta =
            read_module_prop(&live_dir).is_ok_and(|props| metamodule::is_metamodule(&props));
        if needs_reboot(&live_dir, old_is_meta) {
            println!("- Existing module uses mounts/early-boot hooks: reboot required to replace");
            return false;
        }

        was_disabled = live_dir.join(defs::DISABLE_FILE_NAME).exists();
        println!("- Live update: stopping previous version and replacing cleanly");

        let old_uninstaller = live_dir.join("uninstall.sh");
        if old_uninstaller.is_file() {
            let _ = switch_mnt_ns(1);
            run_live_script(&old_uninstaller, Some(("KSU_LIVE_UPDATE", "1")));
        }

        match stash_to_trash(&live_dir, module_id) {
            Ok(target) => stashed = Some(target),
            Err(e) => {
                warn!("Failed to stash existing module {module_id}: {e:#}");
                return false;
            }
        }
    } else {
        println!("- Live install: activating module immediately");
    }

    if let Err(e) = rename(&staged_dir, &live_dir) {
        warn!("Failed to move staged dir to live dir for {module_id}: {e}");
        if let Some(old) = stashed {
            let _ = rename(&old, &live_dir);
        }
        return false;
    }

    if let Some(old) = stashed {
        remove_dir_async_or_sync(&old);
    }

    for marker in [defs::UPDATE_FILE_NAME, defs::REMOVE_FILE_NAME] {
        let p = live_dir.join(marker);
        if p.exists() {
            let _ = remove_file(&p);
        }
    }

    if was_disabled {
        let _ = ensure_file_exists(live_dir.join(defs::DISABLE_FILE_NAME));
    }

    let rule_file = live_dir.join("sepolicy.rule");
    if rule_file.exists() && sepolicy::apply_file(&rule_file).is_err() {
        println!("! Failed to apply sepolicy.rule");
    }

    let _ = restore_syscon(&live_dir);

    if !was_disabled {
        if let Err(e) = switch_mnt_ns(1) {
            warn!("Failed to switch to init mount namespace: {e}");
        }
        for script_name in LIVE_START_SCRIPTS {
            let script_path = live_dir.join(script_name);
            if script_path.is_file() {
                println!("- Running {script_name}");
                run_live_script(&script_path, None);
            }
        }
    }

    info!("Module {module_id} live-applied (overwrite={is_overwrite})");
    if is_overwrite {
        println!("- Live update complete (no reboot needed)");
    } else {
        println!("- Live install complete (no reboot needed)");
    }
    true
}

/// Immediately uninstall a userspace-only module without waiting for reboot.
/// Returns Ok(true) if removed immediately, or Ok(false) if reboot-based removal is required.
pub fn try_live_uninstall(module_id: &str) -> Result<bool> {
    let live_dir = Path::new(defs::MODULE_DIR).join(module_id);
    if is_safe_mode() {
        return Ok(false);
    }

    let is_metamodule =
        read_module_prop(&live_dir).is_ok_and(|props| metamodule::is_metamodule(&props));
    if needs_reboot(&live_dir, is_metamodule) {
        return Ok(false);
    }

    info!("Live-uninstalling module: {module_id}");

    if let Err(e) = metamodule::exec_metauninstall_script(module_id) {
        warn!("Failed to exec metauninstall for {module_id}: {e}");
    }

    let uninstaller = live_dir.join("uninstall.sh");
    if uninstaller.is_file() {
        let _ = switch_mnt_ns(1);
        run_live_script(&uninstaller, None);
    }

    if let Err(e) = crate::module_config::clear_module_configs(module_id) {
        warn!("Failed to clear configs for {module_id}: {e}");
    }

    let staged_dir = Path::new(defs::MODULE_UPDATE_DIR).join(module_id);
    if staged_dir.exists() {
        let _ = remove_dir_all(&staged_dir);
    }

    let stashed = stash_to_trash(&live_dir, module_id)?;
    remove_dir_async_or_sync(&stashed);

    info!("Module {module_id} uninstalled immediately");
    Ok(true)
}

/// Clean any leftover stashed directories from previous live updates/removals on boot.
pub fn clean_trash() {
    let trash = Path::new(defs::HOT_INSTALL_TRASH_DIR);
    if !trash.exists() {
        return;
    }
    let old = Path::new(defs::WORKING_DIR).join("hot_install_trash.old");
    if old.exists() {
        let _ = remove_dir_all(&old);
    }
    if rename(trash, &old).is_err() {
        let _ = remove_dir_all(trash);
        return;
    }
    remove_dir_async_or_sync(&old);
}
