//! How the computer is doing: processor, graphics, memory, network and disk.
//! Linux figures come from /proc, /sys and statvfs, read without root.

use super::{post, Event};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Instant;

const GB: f32 = 1024.0 * 1024.0 * 1024.0;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Snapshot {
    /// 0 to 1.
    pub cpu: f32,
    /// Celsius.
    pub cpu_temp: Option<f32>,
    /// Megahertz.
    pub cpu_mhz: Option<u32>,
    pub gpu: Option<f32>,
    pub gpu_temp: Option<f32>,
    /// Bytes.
    pub vram_used: Option<u64>,
    pub vram_total: Option<u64>,
    /// GB.
    pub ram_used: f32,
    pub ram_total: f32,
    /// Bytes per second.
    pub down: f32,
    pub up: f32,
    /// 0 to 1.
    pub disk: f32,
    /// GB.
    pub disk_free: f32,
    pub disk_total: f32,
}

#[derive(Default)]
pub struct Monitor {
    cpu: Option<(u64, u64)>,
    net: Option<(u64, u64)>,
    at: Option<Instant>,
}

impl Monitor {
    /// Reads a fresh snapshot, measuring rates since the previous call.
    pub fn read(&mut self) -> Snapshot {
        let now = Instant::now();
        let elapsed = self.at.map_or(0.0, |at| now.duration_since(at).as_secs_f32());
        self.at = Some(now);
        let mut snap = read_static();
        #[cfg(target_os = "linux")]
        {
            if let Some((idle, total)) = cpu_times() {
                if let Some((old_idle, old_total)) = self.cpu.replace((idle, total)) {
                    let dt = total.saturating_sub(old_total);
                    let di = idle.saturating_sub(old_idle);
                    if dt > 0 {
                        snap.cpu = (1.0 - di as f32 / dt as f32).clamp(0.0, 1.0);
                    }
                } else {
                    snap.cpu = (1.0 - idle as f32 / total.max(1) as f32).clamp(0.0, 1.0);
                }
            }
            if let Some((rx, tx)) = net_bytes() {
                if let Some((old_rx, old_tx)) = self.net.replace((rx, tx)) {
                    if elapsed > 0.05 {
                        snap.down = rx.saturating_sub(old_rx) as f32 / elapsed;
                        snap.up = tx.saturating_sub(old_tx) as f32 / elapsed;
                    }
                }
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = elapsed;
        snap
    }
}

static MONITOR: Mutex<Option<Monitor>> = Mutex::new(None);
static BUSY: AtomicBool = AtomicBool::new(false);

/// Reads the figures now. Used at startup; later readings come from `look`.
pub fn snapshot() -> Snapshot {
    let mut guard = MONITOR.lock().ok();
    match guard.as_mut() {
        Some(slot) => slot.get_or_insert_with(Monitor::default).read(),
        None => Snapshot::default(),
    }
}

/// Reads the figures on a short thread and posts them.
pub fn look() {
    if BUSY.swap(true, Ordering::Relaxed) {
        return;
    }
    std::thread::spawn(move || {
        let snapshot = snapshot();
        post(Event::System(Box::new(snapshot)));
        BUSY.store(false, Ordering::Relaxed);
    });
}

#[cfg(target_os = "linux")]
fn read_static() -> Snapshot {
    let ram = meminfo().map_or((0.0, 0.0), |(used, total)| (used as f32 / GB, total as f32 / GB));
    let disk = disk_free_root();
    Snapshot {
        cpu_temp: cpu_temp(),
        cpu_mhz: cpu_mhz(),
        gpu: gpu_busy(),
        gpu_temp: gpu_temp(),
        vram_used: read_u64("/sys/class/drm/card1/device/mem_info_vram_used").or_else(|| find_gpu_file_u64("mem_info_vram_used")),
        vram_total: read_u64("/sys/class/drm/card1/device/mem_info_vram_total").or_else(|| find_gpu_file_u64("mem_info_vram_total")),
        ram_used: ram.0,
        ram_total: ram.1,
        disk: disk.0,
        disk_free: disk.1,
        disk_total: disk.2,
        ..Default::default()
    }
}

#[cfg(not(target_os = "linux"))]
fn read_static() -> Snapshot {
    Snapshot::default()
}

fn read_text(path: &str) -> Option<String> {
    std::fs::read_to_string(path).ok().map(|s| s.trim().to_string())
}

fn read_u64(path: &str) -> Option<u64> {
    read_text(path)?.parse().ok()
}

#[cfg(target_os = "linux")]
fn cpu_times() -> Option<(u64, u64)> {
    let text = std::fs::read_to_string("/proc/stat").ok()?;
    let line = text.lines().next()?;
    let mut parts = line.split_whitespace();
    if parts.next()? != "cpu" {
        return None;
    }
    let nums: Vec<u64> = parts.filter_map(|p| p.parse().ok()).take(8).collect();
    if nums.len() < 4 {
        return None;
    }
    let idle = nums[3] + nums.get(4).copied().unwrap_or(0);
    let total: u64 = nums.iter().sum();
    Some((idle, total))
}

#[cfg(target_os = "linux")]
fn meminfo() -> Option<(u64, u64)> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    let get = |key: &str| -> Option<u64> {
        text.lines().find_map(|line| {
            let (name, rest) = line.split_once(':')?;
            (name.trim() == key).then(|| rest.split_whitespace().next()?.parse::<u64>().ok())?
        })
    };
    let total = get("MemTotal")? * 1024;
    let available = get("MemAvailable").unwrap_or_else(|| get("MemFree").unwrap_or(0) * 1024);
    Some((total.saturating_sub(available), total))
}

#[cfg(target_os = "linux")]
fn net_bytes() -> Option<(u64, u64)> {
    let text = std::fs::read_to_string("/proc/net/dev").ok()?;
    let (mut rx, mut tx) = (0u64, 0u64);
    for line in text.lines().skip(2) {
        let Some((name, rest)) = line.split_once(':') else { continue };
        if name.trim() == "lo" {
            continue;
        }
        let fields: Vec<u64> = rest.split_whitespace().filter_map(|p| p.parse().ok()).collect();
        if fields.len() >= 9 {
            rx = rx.saturating_add(fields[0]);
            tx = tx.saturating_add(fields[8]);
        }
    }
    Some((rx, tx))
}

#[cfg(target_os = "linux")]
fn cpu_mhz() -> Option<u32> {
    let mut total = 0u64;
    let mut count = 0u64;
    if let Ok(entries) = std::fs::read_dir("/sys/devices/system/cpu/cpufreq") {
        for entry in entries.flatten() {
            let name = entry.file_name();
            if !name.to_string_lossy().starts_with("policy") {
                continue;
            }
            if let Some(khz) = read_u64(&entry.path().join("scaling_cur_freq").to_string_lossy()) {
                total += khz;
                count += 1;
            }
        }
    }
    if count > 0 {
        return Some((total / count / 1000) as u32);
    }
    let text = std::fs::read_to_string("/proc/cpuinfo").ok()?;
    let mut total = 0.0f32;
    let mut count = 0u32;
    for line in text.lines() {
        if let Some((key, value)) = line.split_once(':') {
            if key.trim() == "cpu MHz" {
                if let Ok(mhz) = value.trim().parse::<f32>() {
                    total += mhz;
                    count += 1;
                }
            }
        }
    }
    (count > 0).then(|| (total / count as f32) as u32)
}

#[cfg(target_os = "linux")]
fn hwmon_dirs() -> Vec<std::path::PathBuf> {
    std::fs::read_dir("/sys/class/hwmon")
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .collect()
}

#[cfg(target_os = "linux")]
fn hwmon_name(dir: &std::path::Path) -> String {
    read_text(&dir.join("name").to_string_lossy()).unwrap_or_default()
}

#[cfg(target_os = "linux")]
fn hwmon_max_temp(dir: &std::path::Path) -> Option<f32> {
    let entries = std::fs::read_dir(dir).ok()?;
    let mut hottest: Option<f32> = None;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("temp") && name.ends_with("_input") {
            if let Some(raw) = read_u64(&entry.path().to_string_lossy()) {
                let celsius = raw as f32 / 1000.0;
                if celsius > 0.0 && celsius < 150.0 {
                    hottest = Some(hottest.map_or(celsius, |h| h.max(celsius)));
                }
            }
        }
    }
    hottest
}

#[cfg(target_os = "linux")]
fn cpu_temp() -> Option<f32> {
    let mut best: Option<f32> = None;
    for dir in hwmon_dirs() {
        let name = hwmon_name(&dir).to_lowercase();
        if ["coretemp", "k10temp", "zenpower", "cpu_thermal"].iter().any(|c| name == *c) {
            if let Some(temp) = hwmon_max_temp(&dir) {
                best = Some(best.map_or(temp, |b| b.max(temp)));
            }
        }
    }
    if best.is_some() {
        return best;
    }
    if let Ok(entries) = std::fs::read_dir("/sys/class/thermal") {
        for entry in entries.flatten() {
            let name = entry.file_name();
            if !name.to_string_lossy().starts_with("thermal_zone") {
                continue;
            }
            let dir = entry.path();
            let kind = read_text(&dir.join("type").to_string_lossy()).unwrap_or_default().to_lowercase();
            if kind.contains("pkg") || kind.contains("cpu") || kind.contains("x86") {
                if let Some(raw) = read_u64(&dir.join("temp").to_string_lossy()) {
                    let celsius = raw as f32 / 1000.0;
                    if celsius > 0.0 && celsius < 150.0 {
                        best = Some(best.map_or(celsius, |b| b.max(celsius)));
                    }
                }
            }
        }
    }
    best
}

#[cfg(target_os = "linux")]
fn gpu_dirs() -> Vec<std::path::PathBuf> {
    std::fs::read_dir("/sys/class/drm")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with("card") && !name.contains('-') {
                let device = entry.path().join("device");
                device.join("gpu_busy_percent").is_file().then_some(device)
            } else {
                None
            }
        })
        .collect()
}

#[cfg(target_os = "linux")]
fn gpu_busy() -> Option<f32> {
    gpu_dirs()
        .into_iter()
        .find_map(|dir| read_u64(&dir.join("gpu_busy_percent").to_string_lossy()))
        .map(|v| (v as f32 / 100.0).clamp(0.0, 1.0))
}

#[cfg(target_os = "linux")]
fn find_gpu_file_u64(file: &str) -> Option<u64> {
    gpu_dirs().into_iter().find_map(|dir| read_u64(&dir.join(file).to_string_lossy()))
}

#[cfg(target_os = "linux")]
fn gpu_temp() -> Option<f32> {
    let mut best: Option<f32> = None;
    for dir in hwmon_dirs() {
        let name = hwmon_name(&dir).to_lowercase();
        if name.contains("amdgpu") || name.contains("nouveau") || name.contains("radeon") || name.contains("i915") || name.contains("xe") {
            if let Some(temp) = hwmon_max_temp(&dir) {
                best = Some(best.map_or(temp, |b| b.max(temp)));
            }
        }
    }
    best
}

#[cfg(target_os = "linux")]
fn disk_free_root() -> (f32, f32, f32) {
    use std::ffi::CString;
    use std::os::raw::c_char;
    let path = CString::new("/").unwrap();
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    let ok = unsafe { libc::statvfs(path.as_ptr() as *const c_char, &mut stat) } == 0;
    if !ok || stat.f_frsize == 0 || stat.f_blocks == 0 {
        return (0.0, 0.0, 0.0);
    }
    let total = stat.f_blocks as u64 * stat.f_frsize as u64;
    let free = stat.f_bavail as u64 * stat.f_frsize as u64;
    let used = total.saturating_sub(free);
    ((used as f32 / total as f32).clamp(0.0, 1.0), free as f32 / GB, total as f32 / GB)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_live_figures_on_linux() {
        #[cfg(target_os = "linux")]
        {
            let mut monitor = Monitor::default();
            let first = monitor.read();
            assert!(first.ram_total > 0.5 && first.ram_used <= first.ram_total);
            assert!(first.disk_total > 0.1 && first.disk <= 1.0);
            assert!(first.cpu <= 1.0);
            assert!(first.cpu_temp.is_none_or(|t| t > 0.0 && t < 150.0));
            assert!(first.gpu_temp.is_none_or(|t| t > 0.0 && t < 150.0));
            let second = monitor.read();
            assert!(second.cpu <= 1.0);
        }
    }
}
