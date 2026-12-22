// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright 2026 Bogdan Shapovalov and the Fury authors

//! The persona catalogue.
//!
//! Built in rather than loaded from disk, so a fresh installation can create a
//! working profile with no setup step. A persona is one real machine's measured
//! configuration; shipping them inside the binary also means an operator cannot
//! accidentally edit one into an impossible device, which would be a detection
//! signal rather than a broken feature.
//!
//! `FURY_PERSONAS` points at a directory of extra `.json` files for anyone
//! building their own — they are added to the built-ins, never replace them.

use fury_shared::persona::Persona;
use serde::Serialize;

/// The chip this Mac calls itself ("Apple M5", "Apple M3 Max"), read once
/// from `machdep.cpu.brand_string`. On Apple silicon it is also the Metal
/// device's name, which is what Chrome puts in the WebGL renderer: checked
/// 28.11.2026 on an M5, real Chrome 158 says "ANGLE Metal Renderer: Apple M5".
/// None off macOS, and on an Intel Mac, whose brand string is the CPU's.
pub fn host_chip() -> Option<&'static str> {
    static CHIP: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    CHIP.get_or_init(|| {
        if !cfg!(target_os = "macos") {
            return None;
        }
        let out = std::process::Command::new("/usr/sbin/sysctl")
            .args(["-n", "machdep.cpu.brand_string"])
            .output()
            .ok()?;
        let chip = String::from_utf8(out.stdout).ok()?.trim().to_string();
        chip.starts_with("Apple ").then_some(chip)
    })
    .as_deref()
}

/// A macOS persona on this Mac names this Mac's chip and reports this Mac's
/// core count, unless the profile pinned a count of its own. See
/// `Persona::name_the_host_chip` for the chip (issue #56).
///
/// The cores, measured the same day on the M5 (10 cores), playground visits
/// with the chip already the host's: personas reporting another count were
/// flagged 6 of 19 (M2's 8 cores: 5 of 15), the ones reporting 10 were 2 of 26.
/// A page can count cores by timing workers, so the claim has to be the real
/// one. An odd count (an 11-core M3 Pro) fails `validate` and is left as the
/// persona has it.
///
/// Every place that turns a persona into a core config goes through here, so
/// the preview shows what the launch will claim.
pub fn fit_to_host(p: &mut Persona, cores_pinned: bool) {
    let Some(chip) = host_chip() else { return };
    if p.os.name != "macOS" {
        return;
    }
    p.name_the_host_chip(chip);
    if !cores_pinned {
        if let Some(n) = std::thread::available_parallelism().ok().map(|n| n.get() as u32) {
            if n % 2 == 0 && n <= 128 {
                p.cpu.cores = n;
            }
        }
    }
}

/// What the interface shows in a persona picker.
#[derive(Debug, Serialize)]
pub struct PersonaSummary {
    pub id: String,
    pub os: String,
    pub gpu: String,
    pub screen: String,
    /// Share of the real population. An operator choosing between two personas
    /// should prefer the common one; a rare-but-real device narrows the crowd
    /// they hide in.
    pub weight: f64,
    pub source: Option<String>,
    /// Not built in: captured on this computer, fetched from the team, or from
    /// FURY_PERSONAS. The picker lists these apart, above the catalogue, where
    /// a tester expected his own machines to be (13.10.2026).
    pub own: bool,
}

pub fn catalogue() -> Vec<PersonaSummary> {
    let builtin: Vec<String> = fury_shared::catalogue::all().into_iter().map(|p| p.id).collect();
    let mut personas = available();
    // Commonest first. Sorting here rather than in the table keeps the table
    // grouped by family, which is how it is read and edited.
    personas.sort_by(|a, b| b.weight.total_cmp(&a.weight));
    personas
        .into_iter()
        .map(|mut p| {
            fit_to_host(&mut p, false);
            p
        })
        .map(|p| PersonaSummary {
            os: format!("{} {}", p.os.name, p.os.display_version()),
            gpu: p.gpu.webgl_renderer.clone(),
            screen: format!("{}×{}", p.screen.width, p.screen.height),
            weight: p.weight,
            source: p.source.clone(),
            own: !builtin.contains(&p.id),
            id: p.id,
        })
        .collect()
}

pub fn all() -> Vec<Persona> {
    // The catalogue lives in the shared crate, where a test refuses to build if
    // any entry describes a machine that cannot exist.
    let mut out: Vec<Persona> = fury_shared::catalogue::all();

    // Two places add to it, never replace it: the folder a capture is kept in
    // when "Use on this computer" is pressed, and FURY_PERSONAS for anyone
    // building their own. The folder came first in a tester's question -- "I
    // took a capture of my machine, how do I use it?" -- and the honest answer
    // then was an environment variable and a reboot.
    load_dir(&crate::paths::personas_dir(), &mut out);
    if let Ok(dir) = std::env::var("FURY_PERSONAS") {
        load_dir(std::path::Path::new(&dir), &mut out);
    }

    out
}

/// Hardware tier of a GPU renderer, used to keep the picker to machines this host can
/// honestly stand behind. Higher is stronger; `None` is a GPU not on the table.
/// Longer names come before their prefixes ("rtx 4070 ti" before "rtx 4070").
fn gpu_rank(renderer: &str) -> Option<u32> {
    let r = renderer.to_ascii_lowercase();
    const RANKS: &[(&str, u32)] = &[
        // NVIDIA GeForce RTX 50 / 40 / 30 / 20 series
        ("rtx 5090", 250), ("rtx 5080", 220), ("rtx 5070 ti", 190), ("rtx 5070", 175),
        ("rtx 5060 ti", 145), ("rtx 5060", 130),
        ("rtx 4090", 200), ("rtx 4080", 180), ("rtx 4070 ti", 165), ("rtx 4070", 160),
        ("rtx 4060 ti", 130), ("rtx 4060", 120),
        ("rtx 3090", 170), ("rtx 3080 ti", 150), ("rtx 3080", 140), ("rtx 3070 ti", 115), ("rtx 3070", 110),
        ("rtx 3060 ti", 100), ("rtx 3060", 95), ("rtx 3050", 70),
        ("rtx 2080 ti", 100), ("rtx 2080", 90), ("rtx 2070", 80), ("rtx 2060", 65),
        // GTX 16 / 10 / 9 series
        ("gtx 1660 ti", 65), ("gtx 1660 super", 65), ("gtx 1660", 60),
        ("gtx 1650 super", 50), ("gtx 1650", 45), ("gtx 1630", 30),
        ("gtx 1080 ti", 80), ("gtx 1080", 70), ("gtx 1070", 60), ("gtx 1060", 40),
        ("gtx 1050 ti", 25), ("gtx 1050", 20),
        ("gtx 980 ti", 45), ("gtx 980", 40), ("gtx 970", 35), ("gtx 960", 25), ("gtx 950", 25),
        // AMD Radeon RX and Vega
        ("rx 9070 xt", 195), ("rx 9070", 180), ("rx 9060 xt", 140),
        ("rx 7900 xtx", 205), ("rx 7900 xt", 190), ("rx 7800 xt", 160), ("rx 7700 xt", 135),
        ("rx 7600", 105),
        ("rx 6950 xt", 165), ("rx 6900 xt", 160), ("rx 6800 xt", 150), ("rx 6800", 140),
        ("rx 6750 xt", 120), ("rx 6700 xt", 120), ("rx 6700", 95),
        ("rx 6650 xt", 95), ("rx 6600 xt", 95), ("rx 6600", 75), ("rx 6500 xt", 45), ("rx 6400", 35),
        ("rx 5700 xt", 90), ("rx 5700", 80), ("rx 5600 xt", 55), ("rx 5500 xt", 40),
        ("rx 590", 40), ("rx 580", 35), ("rx 570", 30), ("rx 560", 20), ("rx 550", 18),
        // Intel Arc and integrated GPUs
        ("arc b580", 130), ("arc b570", 115), ("arc a770", 120), ("arc a750", 110),
        ("arc a580", 90), ("arc a380", 50),
        ("iris", 30), ("uhd graphics 770", 25), ("uhd graphics 630", 20),
        ("uhd graphics 620", 18), ("uhd graphics", 18), ("hd graphics", 12),
        ("radeon(tm) graphics", 22), ("radeon graphics", 22),
        // Apple Silicon (Metal renderer strings; also what `host_chip` reports)
        ("apple m5", 150), ("apple m4 max", 180), ("apple m4 pro", 150), ("apple m4", 130),
        ("apple m3 max", 170), ("apple m3 pro", 140), ("apple m3", 120),
        ("apple m2 max", 150), ("apple m2 pro", 130), ("apple m2", 110),
        ("apple m1 max", 140), ("apple m1 pro", 120), ("apple m1", 100),
        ("mali", 15), ("adreno", 15),
    ];
    RANKS.iter().find(|(name, _)| r.contains(name)).map(|(_, rank)| *rank)
}

/// Tier assumed when the host's GPU name is not in the table above. A host
/// whose card cannot be identified gets the conservative middle tier; a
/// persona with an unidentified card stays out of the picker.
const UNKNOWN_GPU_RANK: u32 = 50;

#[cfg(windows)]
fn host_memory_gb() -> u32 {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetPhysicallyInstalledSystemMemory(total: *mut u64) -> i32;
    }
    let mut kb = 0u64;
    let ok = unsafe { GetPhysicallyInstalledSystemMemory(&mut kb) };
    if ok != 0 && kb > 0 { (kb / (1024 * 1024)) as u32 } else { 0 }
}

#[cfg(target_os = "macos")]
fn host_memory_gb() -> u32 {
    let out = match std::process::Command::new("/usr/sbin/sysctl").args(["-n", "hw.memsize"]).output() {
        Ok(o) => o,
        Err(_) => return 0,
    };
    let bytes: u64 = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap_or(0);
    if bytes == 0 { 0 } else { ((bytes + 512 * 1024 * 1024) / (1024 * 1024 * 1024)) as u32 }
}

#[cfg(target_os = "linux")]
fn host_memory_gb() -> u32 {
    let Ok(text) = std::fs::read_to_string("/proc/meminfo") else { return 0 };
    let kb: u64 = text
        .lines()
        .find_map(|line| {
            let rest = line.strip_prefix("MemTotal:")?;
            rest.split_whitespace().next()?.parse().ok()
        })
        .unwrap_or(0);
    if kb == 0 { 0 } else { ((kb + 512 * 1024) / (1024 * 1024)) as u32 }
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
fn host_memory_gb() -> u32 { 0 }

/// The name of the GPU this machine actually has, as its driver reports it.
///
/// `FURY_HOST_GPU_MODEL` overrides detection (servers, VMs and unusual
/// drivers); otherwise the platform is asked once and the answer is cached.
fn host_gpu_model() -> Option<String> {
    if let Ok(gpu) = std::env::var("FURY_HOST_GPU_MODEL") {
        let gpu = gpu.trim();
        if !gpu.is_empty() {
            return Some(gpu.to_string());
        }
    }
    static DETECTED: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    DETECTED.get_or_init(detect_host_gpu).clone()
}

/// Enumerate real display adapters and return the strongest hardware one.
/// Software adapters (Microsoft Basic Render Driver, WARP) are skipped, so a
/// machine without a GPU driver does not name a fake card.
#[cfg(windows)]
fn detect_host_gpu() -> Option<String> {
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, IDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE,
    };

    fn adapter_score(name: &str) -> u32 {
        if let Some(rank) = gpu_rank(name) {
            return rank;
        }
        let r = name.to_ascii_lowercase();
        if r.contains("microsoft") || r.contains("basic") || r.contains("remote") {
            0
        } else if r.contains("nvidia") || r.contains("geforce") || r.contains("radeon") || r.contains("arc") {
            UNKNOWN_GPU_RANK
        } else {
            1
        }
    }

    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        let mut best: Option<(u32, String)> = None;
        let mut index = 0u32;
        loop {
            let Ok(adapter) = factory.EnumAdapters1(index) else { break };
            index += 1;
            let Ok(desc) = adapter.GetDesc1() else { continue };
            if desc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0 {
                continue;
            }
            let name = String::from_utf16_lossy(&desc.Description);
            let name = name.trim_matches('\0').trim().to_string();
            if name.is_empty() {
                continue;
            }
            let score = adapter_score(&name);
            if score == 0 {
                continue;
            }
            if best.as_ref().is_none_or(|(s, _)| score > *s) {
                best = Some((score, name));
            }
        }
        best.map(|(_, name)| name)
    }
}

#[cfg(target_os = "macos")]
fn detect_host_gpu() -> Option<String> {
    // On Apple silicon the Metal device name is the chip's own name.
    if let Some(chip) = host_chip() {
        return Some(chip.to_string());
    }
    // Intel Macs: the display chipset name from system_profiler.
    let out = std::process::Command::new("/usr/sbin/system_profiler")
        .args(["SPDisplaysDataType", "-detailLevel", "mini"])
        .output()
        .ok()?;
    let text = String::from_utf8(out.stdout).ok()?;
    text.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        (key.trim() == "Chipset Model" && !value.trim().is_empty()).then(|| value.trim().to_string())
    })
}

#[cfg(target_os = "linux")]
fn detect_host_gpu() -> Option<String> {
    // NVIDIA's driver names the board in /proc.
    if let Ok(entries) = std::fs::read_dir("/proc/driver/nvidia/gpus") {
        for entry in entries.flatten() {
            let path = entry.path().join("information");
            if let Ok(text) = std::fs::read_to_string(path) {
                for line in text.lines() {
                    if let Some(model) = line.strip_prefix("Model:") {
                        let model = model.trim();
                        if !model.is_empty() {
                            return Some(model.to_string());
                        }
                    }
                }
            }
        }
    }
    // Everything else through lspci, when it is installed.
    let out = std::process::Command::new("lspci").output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let mut best: Option<(u32, String)> = None;
    for line in text.lines() {
        let lower = line.to_ascii_lowercase();
        if !(lower.contains("vga compatible controller")
            || lower.contains("3d controller")
            || lower.contains("display controller"))
        {
            continue;
        }
        let Some((_, rest)) = line.split_once("controller:").or_else(|| line.split_once("controller: ")) else {
            continue;
        };
        let mut name = rest.trim();
        if let Some((head, _)) = name.rsplit_once(" (rev ") {
            name = head.trim();
        }
        let lower_name = name.to_ascii_lowercase();
        let score = gpu_rank(name).unwrap_or_else(|| {
            if lower_name.contains("nvidia") || lower_name.contains("advanced micro devices") || lower_name.contains("amd") {
                UNKNOWN_GPU_RANK
            } else {
                1
            }
        });
        if best.as_ref().is_none_or(|(s, _)| score > *s) {
            best = Some((score, name.to_string()));
        }
    }
    best.map(|(_, name)| name)
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
fn detect_host_gpu() -> Option<String> { None }

fn host_limits() -> (u32, u32, u32) {
    let cores = std::thread::available_parallelism().map(|n| n.get() as u32).unwrap_or(6);
    let memory = std::env::var("FURY_HOST_MEMORY_GB").ok().and_then(|s| s.trim().parse::<u32>().ok()).filter(|n| *n > 0)
        .unwrap_or_else(host_memory_gb);
    let memory = if memory == 0 { 16 } else { memory };
    let gpu = host_gpu_model();
    let rank = gpu.as_deref().and_then(gpu_rank).unwrap_or(UNKNOWN_GPU_RANK);
    (cores, memory, rank)
}

/// Personas from the catalogue and the machine folders that do not exceed this host's
/// real CPU thread count, physical memory or GPU tier. A persona claiming a stronger
/// card than the host is removed rather than merely discouraged: it cannot be backed
/// by the host's adapter limits, and the picker must not offer it.
pub fn available() -> Vec<Persona> {
    let (cores, memory, rank) = host_limits();
    let all = all();
    let fits = |p: &Persona| {
        p.cpu.cores <= cores
            && p.memory_gb <= memory
            && gpu_rank(&p.gpu.webgl_renderer).is_some_and(|r| r <= rank)
    };
    let mut out: Vec<Persona> = all.iter().filter(|p| fits(p)).cloned().collect();
    if out.is_empty() {
        // A host below every catalogue machine keeps the weakest GPU tier so a
        // profile can still be created and launched instead of the picker going
        // empty (which would also panic the weighted pick).
        let weakest = all.iter().filter_map(|p| gpu_rank(&p.gpu.webgl_renderer)).min();
        if let Some(weakest) = weakest {
            tracing::warn!(cores, memory, rank, weakest, "host is below every catalogue persona; keeping the weakest tier");
            out = all.into_iter().filter(|p| gpu_rank(&p.gpu.webgl_renderer) == Some(weakest)).collect();
        }
    }
    out
}

/// Weighted machine pick over the host-filtered set; the same distribution rule as
/// `fury_shared::catalogue::pick_weighted_on`, without introducing a too-strong GPU.
pub fn pick_weighted_on(roll: u64, os: Option<&str>) -> Persona {
    let all = available();
    let same: Vec<Persona> = all.iter().filter(|p| os.is_none_or(|o| p.os.name == o)).cloned().collect();
    let pool = if same.is_empty() { all } else { same };
    let total: f64 = pool.iter().map(|p| p.weight).sum();
    if total <= 0.0 { return pool.into_iter().next().expect("at least one host-eligible persona"); }
    let unit = (roll >> 11) as f64 / (1u64 << 53) as f64;
    let mut cursor = unit * total;
    for p in &pool { cursor -= p.weight; if cursor < 0.0 { return p.clone(); } }
    pool.into_iter().next_back().expect("at least one host-eligible persona")
}

fn load_dir(dir: &std::path::Path, out: &mut Vec<Persona>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_some_and(|e| e == "json") {
            match std::fs::read_to_string(&path)
                .ok()
                .and_then(|raw| serde_json::from_str::<Persona>(&raw).ok())
            {
                Some(p) if !out.iter().any(|b| b.id == p.id) => out.push(p),
                Some(_) => tracing::warn!(?path, "persona id already present — ignored"),
                None => tracing::warn!(?path, "persona does not parse — ignored"),
            }
        }
    }
}

pub fn load(id: &str) -> anyhow::Result<Persona> {
    available()
        .into_iter()
        .find(|p| p.id == id)
        .ok_or_else(|| anyhow::anyhow!("no persona {id:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Chrome names the WebGPU architecture from Dawn's table (dawn_gpu.rs);
    /// the config corrects a wrong one at launch, but the catalogue itself
    /// should not carry one. "ada" for the RTX 40 series did, until 05.12.2026.
    #[test]
    fn every_built_in_webgpu_architecture_is_dawns() {
        for p in all() {
            let (Some(webgpu), Some(want)) = (
                p.gpu.webgpu.as_ref(),
                fury_shared::dawn_gpu::architecture_for_renderer(&p.gpu.webgl_renderer),
            ) else {
                continue;
            };
            assert_eq!(webgpu.architecture, want, "persona {}", p.id);
        }
    }

    #[test]
    fn every_built_in_persona_is_consistent() {
        let all = all();
        assert!(all.len() >= 12, "only {} personas", all.len());
        for p in &all {
            p.validate()
                .unwrap_or_else(|e| panic!("persona {}: {e:?}", p.id));
        }
    }

    #[test]
    fn the_catalogue_is_sorted_so_common_machines_come_first() {
        // An operator scanning the list should meet the ordinary machines
        // before the rare ones; a rare-but-real device narrows the crowd.
        let weights: Vec<f64> = catalogue().into_iter().map(|p| p.weight).collect();
        assert!(
            weights.windows(2).all(|w| w[0] >= w[1]),
            "catalogue is not ordered by population share: {weights:?}"
        );
    }

    #[test]
    fn the_catalogue_describes_a_device_a_person_can_choose_between() {
        for entry in catalogue() {
            assert!(!entry.os.trim().is_empty());
            assert!(!entry.gpu.trim().is_empty());
            assert!(entry.screen.contains('×'));
            assert!(entry.weight > 0.0);
        }
    }

    #[test]
    fn on_this_mac_a_mac_persona_reports_this_macs_chip_and_cores() {
        let Some(chip) = host_chip() else {
            eprintln!("SKIPPED: not an Apple silicon Mac");
            return;
        };
        // CI's macOS runner is a virtual machine whose brand string the
        // renderer refuses to carry (0.7.4: the test failed there, not here).
        if !fury_shared::persona::plausible_chip(chip) {
            eprintln!("SKIPPED: {chip:?} is not a chip a real Mac reports");
            return;
        }
        let cores = std::thread::available_parallelism().unwrap().get() as u32;
        for mut p in all() {
            let was = p.clone();
            fit_to_host(&mut p, false);
            p.validate().unwrap_or_else(|e| panic!("{}: {e:?}", p.id));
            if p.os.name == "macOS" {
                assert!(p.gpu.webgl_renderer.contains(&format!("Metal Renderer: {chip},")), "{}", p.gpu.webgl_renderer);
                if cores % 2 == 0 {
                    assert_eq!(p.cpu.cores, cores, "{}", p.id);
                }
                let mut pinned = was.clone();
                fit_to_host(&mut pinned, true);
                assert_eq!(pinned.cpu.cores, was.cpu.cores, "a pinned count stays");
            } else {
                assert_eq!(serde_json::to_value(&p).unwrap(), serde_json::to_value(&was).unwrap(), "{}", p.id);
            }
        }
    }

    #[test]
    fn an_unknown_persona_is_an_error_not_a_default() {
        // Falling back to some other device would give a profile a fingerprint
        // its owner never chose, and they would not find out.
        assert!(load("no-such-persona").is_err());
    }

    #[test]
    fn gpu_ranks_separate_tiers_and_cover_common_cards() {
        let rank = |s: &str| gpu_rank(s).unwrap_or_else(|| panic!("no rank for {s}"));
        assert!(rank("NVIDIA GeForce GTX 1650 SUPER") > rank("NVIDIA GeForce GTX 1650"));
        assert!(rank("NVIDIA GeForce RTX 4070 Ti") > rank("NVIDIA GeForce RTX 4070"));
        assert!(rank("NVIDIA GeForce RTX 4060") > rank("NVIDIA GeForce GTX 1660"));
        assert_eq!(
            rank("ANGLE (NVIDIA, NVIDIA GeForce RTX 3060 Direct3D11 vs_5_0 ps_5_0, D3D11)"),
            rank("NVIDIA GeForce RTX 3060")
        );
        assert!(rank("ANGLE (Apple, ANGLE Metal Renderer: Apple M1, Unspecified Version)") > 0);
        assert!(rank("Apple M4 Pro") > rank("Apple M1"));
        assert!(rank("AMD Radeon RX 6600") > rank("AMD Radeon RX 580"));
        assert!(rank("Intel(R) Iris(R) Xe Graphics") > rank("Intel(R) UHD Graphics 620"));
        assert_eq!(gpu_rank("Some Unknown Accelerator 9000"), None);
    }

    #[test]
    fn host_gpu_is_detected_not_hard_coded() {
        // What this returns comes from the platform (or FURY_HOST_GPU_MODEL overrides it).
        // A machine without a usable adapter may return None, and host_limits then
        // falls back to the conservative tier instead of assuming one model.
        let gpu = host_gpu_model();
        eprintln!("host gpu detected: {gpu:?}");
        if let Some(name) = gpu {
            assert!(!name.trim().is_empty());
        }
    }

    #[test]
    fn available_personas_are_never_empty() {
        assert!(!available().is_empty(), "host must have at least one eligible persona");
    }
}
