//! gate-enumerate — self-enumeration for every Gaia gate
//!
//! Each gate runs this to discover its own silicon, PCI devices,
//! NVMe drives, GPUs, USB, network interfaces, and UEFI variables.
//!
//! On Linux: reads /sys/firmware/efi/vars/, /sys/class/pci_bus/, /proc/cpuinfo
//! On Windows: uses WMI via powershell subprocess
//!
//! Outputs JSON that feeds into the mesh via sourDough redox.
//! No Python. Pure Rust. plasmidBin crate.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::process::Command;

#[derive(Debug, Serialize, Deserialize)]
struct GateEnumeration {
    gate: String,
    hostname: String,
    os: String,
    arch: String,
    timestamp: String,
    cpu: CpuInfo,
    memory_mb: u64,
    gpus: Vec<GpuInfo>,
    nvme: Vec<NvmeInfo>,
    usb: Vec<UsbInfo>,
    network: Vec<NetInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    uefi_vars: Option<BTreeMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bios_settings: Option<BTreeMap<String, String>>,
    blake3_id: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct CpuInfo {
    model: String,
    cores: u32,
    threads: u32,
    arch: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct GpuInfo {
    name: String,
    status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    vram_mb: Option<u64>,
    pci_id: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct NvmeInfo {
    name: String,
    size_gb: u64,
    status: String,
    pci_id: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct UsbInfo {
    name: String,
    vid_pid: String,
    status: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct NetInfo {
    name: String,
    ip: String,
    mac: String,
}

fn run_cmd(program: &str, args: &[&str]) -> String {
    Command::new(program)
        .args(args)
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

fn get_hostname() -> String {
    #[cfg(target_os = "linux")]
    { run_cmd("hostname", &[]) }
    #[cfg(target_os = "windows")]
    { std::env::var("COMPUTERNAME").unwrap_or_else(|_| run_cmd("hostname", &[])) }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    { "unknown".into() }
}

fn get_os() -> String {
    #[cfg(target_os = "linux")]
    {
        let release = run_cmd("cat", &["/etc/os-release"]);
        release
            .lines()
            .find(|l| l.starts_with("PRETTY_NAME="))
            .map(|l| l.trim_start_matches("PRETTY_NAME=").trim_matches('"').to_string())
            .unwrap_or_else(|| "Linux".into())
    }
    #[cfg(target_os = "windows")]
    {
        let ver = run_cmd("cmd", &["/c", "ver"]);
        if ver.is_empty() { "Windows".into() } else { ver }
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    { "unknown".into() }
}

fn enumerate_cpu() -> CpuInfo {
    #[cfg(target_os = "linux")]
    {
        let cpuinfo = run_cmd("cat", &["/proc/cpuinfo"]);
        let model = cpuinfo.lines()
            .find(|l| l.starts_with("model name"))
            .map(|l| l.split(':').nth(1).unwrap_or("").trim().to_string())
            .unwrap_or_default();
        let cores: u32 = run_cmd("nproc", &[]).parse().unwrap_or(0);
        CpuInfo { model, cores, threads: cores, arch: std::env::consts::ARCH.into() }
    }
    #[cfg(target_os = "windows")]
    {
        let model = run_cmd("powershell", &["-Command", "(Get-CimInstance Win32_Processor).Name"]);
        let cores: u32 = run_cmd("powershell", &["-Command", "(Get-CimInstance Win32_Processor).NumberOfCores"])
            .parse().unwrap_or(0);
        let threads: u32 = run_cmd("powershell", &["-Command", "(Get-CimInstance Win32_Processor).NumberOfLogicalProcessors"])
            .parse().unwrap_or(0);
        CpuInfo { model, cores, threads, arch: std::env::consts::ARCH.into() }
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    { CpuInfo { model: "unknown".into(), cores: 0, threads: 0, arch: std::env::consts::ARCH.into() } }
}

fn enumerate_gpus() -> Vec<GpuInfo> {
    #[cfg(target_os = "linux")]
    {
        let lspci = run_cmd("lspci", &["-nn"]);
        lspci.lines()
            .filter(|l| l.contains("VGA") || l.contains("3D controller") || l.contains("Display"))
            .map(|l| GpuInfo {
                name: l.split(']').last().unwrap_or(l).trim().to_string(),
                status: "detected".into(),
                vram_mb: None,
                pci_id: l.split_whitespace().next().unwrap_or("").to_string(),
            })
            .collect()
    }
    #[cfg(target_os = "windows")]
    {
        let out = run_cmd("powershell", &["-Command",
            "Get-PnpDevice -Class Display | ForEach-Object { $_.FriendlyName + '|' + $_.Status + '|' + $_.InstanceId }"
        ]);
        out.lines()
            .filter(|l| l.contains('|'))
            .map(|l| {
                let parts: Vec<&str> = l.split('|').collect();
                GpuInfo {
                    name: parts.first().unwrap_or(&"").to_string(),
                    status: parts.get(1).unwrap_or(&"").to_string(),
                    vram_mb: None,
                    pci_id: parts.get(2).unwrap_or(&"").to_string(),
                }
            })
            .collect()
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    { vec![] }
}

fn enumerate_nvme() -> Vec<NvmeInfo> {
    #[cfg(target_os = "linux")]
    {
        let out = run_cmd("lsblk", &["-d", "-o", "NAME,SIZE,MODEL,TRAN", "-J"]);
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&out) {
            if let Some(devs) = v["blockdevices"].as_array() {
                return devs.iter()
                    .filter(|d| d["tran"].as_str() == Some("nvme"))
                    .map(|d| NvmeInfo {
                        name: d["model"].as_str().unwrap_or("").trim().to_string(),
                        size_gb: d["size"].as_str().unwrap_or("0")
                            .trim_end_matches('G').parse().unwrap_or(0),
                        status: "OK".into(),
                        pci_id: d["name"].as_str().unwrap_or("").to_string(),
                    })
                    .collect();
            }
        }
        vec![]
    }
    #[cfg(target_os = "windows")]
    {
        let out = run_cmd("powershell", &["-Command",
            "Get-PnpDevice -Class DiskDrive | ForEach-Object { $_.FriendlyName + '|' + $_.Status + '|' + $_.InstanceId }"
        ]);
        out.lines()
            .filter(|l| l.contains('|') && (l.contains("NVMe") || l.contains("SSD") || l.contains("WD")))
            .map(|l| {
                let parts: Vec<&str> = l.split('|').collect();
                NvmeInfo {
                    name: parts.first().unwrap_or(&"").to_string(),
                    size_gb: 0,
                    status: parts.get(1).unwrap_or(&"").to_string(),
                    pci_id: parts.get(2).unwrap_or(&"").to_string(),
                }
            })
            .collect()
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    { vec![] }
}

/// On Linux, read UEFI variables from /sys/firmware/efi/vars/
#[cfg(target_os = "linux")]
fn enumerate_uefi_vars() -> Option<BTreeMap<String, String>> {
    use std::fs;
    let efi_path = std::path::Path::new("/sys/firmware/efi/vars");
    if !efi_path.exists() {
        // Try efivars
        let efivars = std::path::Path::new("/sys/firmware/efi/efivars");
        if efivars.exists() {
            let mut vars = BTreeMap::new();
            if let Ok(entries) = fs::read_dir(efivars) {
                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().to_string();
                    if name.contains("Setup") || name.contains("4G")
                        || name.contains("Boot") || name.contains("AMD")
                    {
                        let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
                        vars.insert(name, format!("{size} bytes"));
                    }
                }
            }
            return if vars.is_empty() { None } else { Some(vars) };
        }
        return None;
    }
    None
}

#[cfg(target_os = "windows")]
fn enumerate_uefi_vars() -> Option<BTreeMap<String, String>> {
    None // Windows UEFI vars locked (error 1314)
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
fn enumerate_uefi_vars() -> Option<BTreeMap<String, String>> { None }

fn main() -> Result<()> {
    let gate_name = std::env::var("GAIA_GATE")
        .unwrap_or_else(|_| get_hostname());

    let cpu = enumerate_cpu();
    let gpus = enumerate_gpus();
    let nvme = enumerate_nvme();
    let uefi_vars = enumerate_uefi_vars();

    let enumeration = GateEnumeration {
        gate: gate_name.clone(),
        hostname: get_hostname(),
        os: get_os(),
        arch: std::env::consts::ARCH.into(),
        timestamp: chrono_simple_now(),
        cpu,
        memory_mb: get_memory_mb(),
        gpus,
        nvme,
        usb: vec![], // TODO: enumerate USB
        network: vec![], // TODO: enumerate network
        uefi_vars,
        bios_settings: None,
        blake3_id: String::new(), // filled below
    };

    let json = serde_json::to_string_pretty(&enumeration)
        .context("serialize enumeration")?;

    // BLAKE3 identity of this enumeration
    let hash = blake3::hash(json.as_bytes());
    let mut final_enum = enumeration;
    final_enum.blake3_id = hash.to_hex().to_string();

    let final_json = serde_json::to_string_pretty(&final_enum)?;
    println!("{final_json}");

    // Write to data/gut/ if in Gaia directory
    let gut_path = format!("data/gut/gate-enum-{gate_name}.json");
    if let Ok(()) = std::fs::write(&gut_path, &final_json) {
        eprintln!("Saved: {gut_path}");
    }

    Ok(())
}

fn chrono_simple_now() -> String {
    // Simple timestamp without chrono dependency
    run_cmd(
        if cfg!(target_os = "windows") { "powershell" } else { "date" },
        if cfg!(target_os = "windows") { &["-Command", "Get-Date -Format o"] }
        else { &["+%Y-%m-%dT%H:%M:%S%z"] },
    )
}

fn get_memory_mb() -> u64 {
    #[cfg(target_os = "linux")]
    {
        let meminfo = run_cmd("cat", &["/proc/meminfo"]);
        meminfo.lines()
            .find(|l| l.starts_with("MemTotal:"))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|s| s.parse::<u64>().ok())
            .map(|kb| kb / 1024)
            .unwrap_or(0)
    }
    #[cfg(target_os = "windows")]
    {
        run_cmd("powershell", &["-Command",
            "[math]::Round((Get-CimInstance Win32_ComputerSystem).TotalPhysicalMemory/1MB)"
        ]).parse().unwrap_or(0)
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    { 0 }
}
