//! Hark launcher library.
//!
//! Exposing the application logic as a lib target allows integration tests,
//! benchmarks and fuzz harnesses to reuse `Engine` and the providers without
//! going through the GTK binary entrypoint. The `main.rs` binary is a thin
//! wrapper around this crate.

pub mod config;
pub mod engine;
pub mod ipc;
mod private_dir;
pub mod providers;
pub mod theme;
pub mod typos;
pub mod ui;
pub mod usage;

#[cfg(test)]
pub(crate) mod test_support;

#[cfg(feature = "bench")]
pub mod bench;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// True when Hark itself pinned `VK_DRIVER_FILES` to an integrated GPU ICD.
/// Child apps launched by Hark clear it so games/GPU apps retain full access
/// to discrete GPUs and the user's normal Vulkan loader selection.
static VK_PINNED_BY_HARK: AtomicBool = AtomicBool::new(false);

/// On hybrid-GPU systems, pin GTK's Vulkan renderer to the integrated GPU ICD
/// so the launcher never loads proprietary dGPU drivers or llvmpipe (saves
/// ~107 MB RSS and keeps the dGPU asleep). Respects explicit `GSK_RENDERER`,
/// `VK_DRIVER_FILES`, and `VK_ICD_FILENAMES` env overrides.
pub fn prefer_igpu_vulkan() {
    if std::env::var_os("GSK_RENDERER").is_some()
        || std::env::var_os("VK_DRIVER_FILES").is_some()
        || std::env::var_os("VK_ICD_FILENAMES").is_some()
    {
        return;
    }
    let icds = list_vulkan_icds(&[
        Path::new("/usr/share/vulkan/icd.d"),
        Path::new("/etc/vulkan/icd.d"),
    ]);
    if let Some(igpu) = select_igpu_icd(&icds) {
        std::env::set_var("VK_DRIVER_FILES", igpu);
        VK_PINNED_BY_HARK.store(true, Ordering::Release);
    }
}

/// Strip Hark's own `VK_DRIVER_FILES` pin from a spawned child command.
pub fn restore_child_vk_env(cmd: &mut std::process::Command) {
    if VK_PINNED_BY_HARK.load(Ordering::Acquire) {
        cmd.env_remove("VK_DRIVER_FILES");
    }
}

/// Return a `gio::AppLaunchContext` with Hark's `VK_DRIVER_FILES` pin unset,
/// or `None` when Hark didn't set one.
pub fn child_launch_context() -> Option<gio::AppLaunchContext> {
    if !VK_PINNED_BY_HARK.load(Ordering::Acquire) {
        return None;
    }
    use gio::prelude::AppLaunchContextExt;
    let ctx = gio::AppLaunchContext::new();
    ctx.unsetenv("VK_DRIVER_FILES");
    Some(ctx)
}

/// Send a single request directly over Hyprland's IPC Unix socket
/// (`$XDG_RUNTIME_DIR/hypr/$HYPRLAND_INSTANCE_SIGNATURE/.socket.sock`),
/// avoiding a ~5 ms `hyprctl` fork/exec (~25 µs round-trip). Returns `None`
/// when unavailable so callers can fall back cleanly.
#[cfg(unix)]
pub fn hypr_ipc(request: &str) -> Option<String> {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    let sig = std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE")?;
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")?;
    let path = PathBuf::from(runtime)
        .join("hypr")
        .join(sig)
        .join(".socket.sock");
    let mut stream = UnixStream::connect(path).ok()?;
    let timeout = Some(Duration::from_millis(100));
    let _ = stream.set_read_timeout(timeout);
    let _ = stream.set_write_timeout(timeout);
    stream.write_all(request.as_bytes()).ok()?;
    let _ = stream.shutdown(std::net::Shutdown::Write);
    let mut resp = String::new();
    stream.read_to_string(&mut resp).ok()?;
    Some(resp)
}

fn list_vulkan_icds(dirs: &[&Path]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for dir in dirs {
        let Ok(rd) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let p = entry.path();
            let name = p
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if name.ends_with(".json") && p.is_file() {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

/// Pick an integrated GPU ICD only when multiple ICDs exist (e.g. hybrid
/// AMD/Intel + NVIDIA or iGPU + llvmpipe). Never forces an ICD on single-GPU
/// systems and skips 32-bit `i686` manifests.
fn select_igpu_icd(icds: &[PathBuf]) -> Option<&Path> {
    if icds.len() < 2 {
        return None;
    }
    const PREFERRED: &[&str] = &[
        "radeon_icd",
        "intel_icd",
        "intel_hasvk_icd",
        "asahi_icd",
        "panfrost_icd",
        "freedreno_icd",
        "lima_icd",
        "v3d_icd",
    ];
    for prefix in PREFERRED {
        if let Some(found) = icds.iter().find(|p| {
            let name = p
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            name.starts_with(prefix) && !name.contains("i686")
        }) {
            return Some(found.as_path());
        }
    }
    None
}

#[cfg(test)]
mod vk_icd_tests {
    use super::select_igpu_icd;
    use std::path::PathBuf;

    fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    #[test]
    fn hybrid_amd_nvidia_prefers_radeon() {
        let icds = vec![
            p("/usr/share/vulkan/icd.d/lvp_icd.json"),
            p("/usr/share/vulkan/icd.d/nvidia_icd.json"),
            p("/usr/share/vulkan/icd.d/radeon_icd.json"),
        ];
        assert_eq!(
            select_igpu_icd(&icds),
            Some(p("/usr/share/vulkan/icd.d/radeon_icd.json").as_path())
        );
    }

    #[test]
    fn hybrid_intel_nvidia_prefers_intel_and_skips_i686() {
        let icds = vec![
            p("/usr/share/vulkan/icd.d/intel_icd.i686.json"),
            p("/usr/share/vulkan/icd.d/intel_icd.x86_64.json"),
            p("/usr/share/vulkan/icd.d/nvidia_icd.json"),
        ];
        assert_eq!(
            select_igpu_icd(&icds),
            Some(p("/usr/share/vulkan/icd.d/intel_icd.x86_64.json").as_path())
        );
    }

    #[test]
    fn single_gpu_or_nvidia_only_returns_none() {
        assert_eq!(
            select_igpu_icd(&[p("/usr/share/vulkan/icd.d/radeon_icd.json")]),
            None
        );
        assert_eq!(
            select_igpu_icd(&[
                p("/usr/share/vulkan/icd.d/lvp_icd.json"),
                p("/usr/share/vulkan/icd.d/nvidia_icd.json"),
            ]),
            None
        );
    }
}
