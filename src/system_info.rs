use crate::helpers::{avg_vecu32, nvd_r2u64, pop_4u8};
use serde::Serialize;
use sysinfo::MemoryRefreshKind;
use tokio::io::AsyncReadExt;

/*
typedef struct {
    uint8_t cpu_usage;
    uint16_t ram_max;
    uint8_t ram_usage;
    char ram_unit[4];
    uint8_t gpu_usage;
    uint16_t vram_max;
    uint8_t vram_usage;
    char vram_unit[4];
} DataStruct;
*/

#[derive(Serialize, Debug, Clone)]
pub struct SystemInfo {
    pub cpu_usage: u8,
    pub ram_max: u16,
    pub ram_usage: u8,
    pub ram_unit: [u8; 4],
    pub gpu_usage: u8,
    pub vram_max: u16,
    pub vram_usage: u8,
    pub vram_unit: [u8; 4],
}

impl SystemInfo {
    fn get_unit(exp: u32) -> String {
        match exp {
            0 => "B",
            1 => "KB",
            2 => "MB",
            3 => "GB",
            4 => "TB",
            _ => "UB",
        }
        .to_owned()
    }

    fn get_exp(num: u64, base: u64) -> u32 {
        match num {
            x if x > u64::pow(base, 4) => 4,
            x if x > u64::pow(base, 3) => 3,
            x if x > u64::pow(base, 2) => 2,
            x if x > base => 1,
            _ => 0,
        }
    }

    pub async fn get_system_info(system_info: &mut sysinfo::System) -> Self {
        // Need to refresh only CPU and RAM => big boost when combined with reusing system_info
        // system_info.refresh_all();
        system_info.refresh_memory_specifics(MemoryRefreshKind::new().with_ram());
        let base = 1024;

        let ram_max = system_info.total_memory();
        let ram_exp = Self::get_exp(ram_max, base);

        let gpu_info = GpuInfo::get_gpu_info().await;
        let vram_mult = u64::pow(base, 2); // MiB

        let vram_max = match &gpu_info {
            Some(gi) => gi.vram_max * vram_mult,
            None => 0,
        };
        let vram_exp = Self::get_exp(vram_max, base);

        // Refresh only CPU usage before reading
        system_info.refresh_cpu_usage();
        SystemInfo {
            cpu_usage: avg_vecu32(
                system_info
                    .cpus()
                    .iter()
                    .map(|c| c.cpu_usage() as u32)
                    .collect(),
            ) as u8,
            // cpu_usage: system_info.cpus().first().unwrap().cpu_usage() as u8,
            ram_max: (ram_max as f64 / u64::pow(base, ram_exp) as f64 * 10.0) as u16,
            ram_usage: (system_info.used_memory() as f64 / ram_max as f64 * 100.0) as u8,
            ram_unit: pop_4u8(Self::get_unit(ram_exp).as_bytes()),
            gpu_usage: match &gpu_info {
                Some(gi) => gi.gpu_usage as u8,
                None => u8::MAX,
            },
            vram_max: (vram_max as f64 / u64::pow(base, vram_exp) as f64 * 10.0) as u16,
            vram_usage: match &gpu_info {
                Some(gi) => {
                    (gi.vram_used as f64 * vram_mult as f64 / vram_max as f64 * 100.0) as u8
                }
                None => u8::MAX,
            },
            vram_unit: pop_4u8(Self::get_unit(vram_exp).as_bytes()),
        }
    }
}

#[derive(Serialize, Debug, Clone)]
pub struct GpuInfo {
    pub gpu_usage: u64,
    pub vram_max: u64,
    pub vram_used: u64,
}

impl GpuInfo {
    pub async fn get_gpu_info() -> Option<Self> {
        // no nvidia-smi on macOS
        #[cfg(target_os = "macos")]
        return macos_gpu_info().await;

        #[cfg(not(target_os = "macos"))]
        return nvidia_gpu_info().await;
    }

    #[cfg_attr(target_os = "macos", allow(dead_code))]
    async fn nvidia_gpu_info() -> Option<Self> {
        // TODO: AMD support
        let Ok(mut cmd) = tokio::process::Command::new("nvidia-smi")
            .arg("-q")
            .arg("-x")
            .stdout(std::process::Stdio::piped())
            .spawn()
        else {
            return None;
        };

        let stdout = cmd.stdout.take().unwrap();
        let mut stdout_reader = tokio::io::BufReader::new(stdout);
        let mut mut_stdout = String::new();
        if stdout_reader.read_to_string(&mut mut_stdout).await.is_err() {
            return None;
        };

        match xmltojson::to_json(&mut_stdout) {
            Ok(json) => {
                let g = json["nvidia_smi_log"]["gpu"].to_owned();

                let Some(gpu_usage) = nvd_r2u64(g["utilization"]["gpu_util"].to_string()) else {
                    return None;
                };
                let Some(vram_max) = nvd_r2u64(g["fb_memory_usage"]["total"].to_string()) else {
                    return None;
                };
                let Some(vram_used) = nvd_r2u64(g["fb_memory_usage"]["used"].to_string()) else {
                    return None;
                };

                Some(GpuInfo {
                    gpu_usage,
                    vram_max,
                    vram_used,
                })
            }
            Err(_) => None,
        }
    }
}

// GPU counters the driver exposes: IOAccelerator -> PerformanceStatistics.
#[cfg(target_os = "macos")]
async fn macos_gpu_info() -> Option<GpuInfo> {
    const MIB: u64 = 1024 * 1024;

    let output = tokio::process::Command::new("/usr/sbin/ioreg")
        .args(["-r", "-c", "IOAccelerator", "-d", "1", "-w", "0"])
        .output()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }

    let text = String::from_utf8_lossy(&output.stdout);
    let mut busiest: Option<GpuInfo> = None;

    for line in text
        .lines()
        .filter(|line| line.contains("\"PerformanceStatistics\""))
    {
        let (Some(usage), Some(used), Some(total)) = (
            ioreg_stat(line, "Device Utilization %"),
            ioreg_stat(line, "In use system memory"),
            // Apple GPUs share RAM, so this pool is the closest thing to VRAM
            ioreg_stat(line, "Alloc system memory"),
        ) else {
            continue;
        };
        if total == 0 {
            continue;
        }

        let gpu = GpuInfo {
            gpu_usage: usage.min(100),
            vram_max: total / MIB,
            vram_used: (used / MIB).min(total / MIB),
        };
        if busiest
            .as_ref()
            .map_or(true, |best| best.gpu_usage < gpu.gpu_usage)
        {
            busiest = Some(gpu);
        }
    }

    busiest
}

// reads "key"=value from an ioreg line
#[cfg(target_os = "macos")]
fn ioreg_stat(line: &str, key: &str) -> Option<u64> {
    // trailing quote so "In use system memory (driver)" doesn't match
    let pattern = format!("\"{key}\"=");
    let rest = &line[line.find(&pattern)? + pattern.len()..];
    let end = rest.find(|character| character == ',' || character == '}')?;
    rest[..end].trim().parse().ok()
}
