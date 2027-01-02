use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use sysinfo::{CpuRefreshKind, MemoryRefreshKind, RefreshKind, System};

use super::pack::{ComputeMode, IndexingResources, SearchSettings};

const WAIT_SLICE: Duration = Duration::from_millis(25);
const SAMPLE_INTERVAL: Duration = Duration::from_secs(2);
const LOW_MEM_PERCENT: u64 = 15;
const LOW_MEM_FLOOR_BYTES: u64 = 1_536 * 1024 * 1024;
const LARGE_RAM_THRESHOLD: u64 = 4 * 1024 * 1024 * 1024;
const BUSY_CPU_THRESHOLD: f32 = 70.0;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum SystemPressure {
    #[default]
    Normal,
    BusyCpu,
    LowPower,
    LowMemory,
    Thermal,
}

impl SystemPressure {
    #[must_use]
    pub(crate) const fn label(self) -> Option<&'static str> {
        match self {
            Self::Normal => None,
            Self::BusyCpu => Some("System busy"),
            Self::LowPower => Some(if cfg!(target_os = "macos") {
                "Low Power Mode"
            } else if cfg!(windows) {
                "Energy Saver"
            } else {
                "Power Saver"
            }),
            Self::LowMemory => Some("Low memory"),
            Self::Thermal => Some("Thermal limit"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ResourceBudget {
    pub slots: usize,
    pub ctx_size: usize,
    pub batch_size: usize,
    pub server_threads: Option<usize>,
    pub http_threads: Option<usize>,
    pub mtmd_batch_max_tokens: Option<usize>,
    pub low_process_priority: bool,
    pub disable_polling: bool,
    pub idle_timeout: Duration,
    pub text_batch_size: usize,
    pub media_batch_size: usize,
    pub max_request_tokens: usize,
    pub passage_batch_size: usize,
    pub flush_batch_max_tokens: usize,
    pub actor_media_batch_size: usize,
    pub decode_workers: usize,
    pub prep_workers: usize,
    pub prefetch_slots: usize,
    pub text_pull_batch: usize,
    pub text_batch_max_bytes: u64,
    pub media_pull_batch: usize,
    pub video_pipeline_window: usize,
    pub ffmpeg_threads: Option<usize>,
}

impl ResourceBudget {
    #[must_use]
    pub(crate) fn for_host(resources: IndexingResources, use_gpu: bool) -> Self {
        Self::for_machine(resources, host_cores(), use_gpu)
    }

    #[must_use]
    pub(crate) fn for_settings(settings: SearchSettings) -> Self {
        Self::for_host(settings.resources, settings.compute == ComputeMode::Auto)
    }

    #[must_use]
    pub(crate) fn for_machine(resources: IndexingResources, cores: usize, use_gpu: bool) -> Self {
        let cores = cores.max(1);
        match resources {
            IndexingResources::Low => Self {
                slots: 1,
                ctx_size: 4096,
                batch_size: 4096,
                server_threads: Some(if use_gpu {
                    (cores / 8).clamp(1, 2)
                } else {
                    (cores / 4).clamp(1, 2)
                }),
                http_threads: Some(2),
                mtmd_batch_max_tokens: Some(512),
                low_process_priority: true,
                disable_polling: true,
                idle_timeout: Duration::from_secs(60),
                text_batch_size: if use_gpu { 4 } else { 2 },
                media_batch_size: 1,
                max_request_tokens: 1_536,
                passage_batch_size: if use_gpu { 4 } else { 2 },
                flush_batch_max_tokens: if use_gpu { 2_048 } else { 1_536 },
                actor_media_batch_size: if use_gpu { 2 } else { 1 },
                decode_workers: 1,
                prep_workers: 1,
                prefetch_slots: 0,
                text_pull_batch: 8,
                text_batch_max_bytes: 64 * 1024,
                media_pull_batch: 2,
                video_pipeline_window: 1,
                ffmpeg_threads: Some(1),
            },
            IndexingResources::Balanced => {
                let slots = if use_gpu { 2 } else { 1 };
                let gpu_threads = (cores / 4).clamp(1, 4).min(cores);
                let cpu_threads = (cores / 2).clamp(1, 6).min(cores);
                Self {
                    slots,
                    ctx_size: slots * 4096,
                    batch_size: 4096,
                    server_threads: Some(if use_gpu { gpu_threads } else { cpu_threads }),
                    http_threads: Some(if use_gpu { 4 } else { 2 }),
                    mtmd_batch_max_tokens: None,
                    low_process_priority: false,
                    disable_polling: true,
                    idle_timeout: Duration::from_secs(180),
                    text_batch_size: if use_gpu { 8 } else { 4 },
                    media_batch_size: if use_gpu { 2 } else { 1 },
                    max_request_tokens: 2_560,
                    passage_batch_size: if use_gpu { 16 } else { 4 },
                    flush_batch_max_tokens: if use_gpu { 6_144 } else { 2_560 },
                    actor_media_batch_size: if use_gpu { 4 } else { 2 },
                    decode_workers: (cores / 4).clamp(1, 3),
                    prep_workers: 2,
                    prefetch_slots: 1,
                    text_pull_batch: 16,
                    text_batch_max_bytes: 128 * 1024,
                    media_pull_batch: 4,
                    video_pipeline_window: 4,
                    ffmpeg_threads: Some((cores / 4).clamp(1, 4)),
                }
            }
            IndexingResources::Max => {
                let slots = if use_gpu { 4 } else { 2 };
                let max_cpu_threads = if cores >= 10 {
                    (cores - 2).clamp(4, 12)
                } else {
                    cores.clamp(1, 8)
                };
                Self {
                    slots,
                    ctx_size: slots * 4096,
                    batch_size: if use_gpu { 8192 } else { 4096 },
                    server_threads: (!use_gpu).then_some(max_cpu_threads),
                    http_threads: None,
                    mtmd_batch_max_tokens: None,
                    low_process_priority: false,
                    disable_polling: false,
                    idle_timeout: Duration::from_secs(300),
                    text_batch_size: if use_gpu { 8 } else { 4 },
                    media_batch_size: 2,
                    max_request_tokens: 3_072,
                    passage_batch_size: if use_gpu { 32 } else { 8 },
                    flush_batch_max_tokens: if use_gpu { 12_288 } else { 4_096 },
                    actor_media_batch_size: if use_gpu { 8 } else { 4 },
                    decode_workers: cores.saturating_sub(2).clamp(1, 6),
                    prep_workers: usize::MAX,
                    prefetch_slots: 2,
                    text_pull_batch: 32,
                    text_batch_max_bytes: 256 * 1024,
                    media_pull_batch: 8,
                    video_pipeline_window: 8,
                    ffmpeg_threads: None,
                }
            }
        }
    }
}

#[must_use]
pub(crate) fn host_cores() -> usize {
    std::thread::available_parallelism().map_or(4, NonZeroUsize::get)
}

#[derive(Clone, Copy, Debug)]
struct HostSnapshot {
    thermal: bool,
    low_power: bool,
    total_mem: u64,
    avail_mem: u64,
    cpu_usage: Option<f32>,
    in_background: bool,
}

#[must_use]
fn classify_pressure(snap: HostSnapshot) -> SystemPressure {
    if snap.thermal {
        return SystemPressure::Thermal;
    }
    if is_low_memory(snap.total_mem, snap.avail_mem) {
        return SystemPressure::LowMemory;
    }
    if snap.low_power {
        return SystemPressure::LowPower;
    }
    if snap.in_background && snap.cpu_usage.is_some_and(|u| u >= BUSY_CPU_THRESHOLD) {
        return SystemPressure::BusyCpu;
    }
    SystemPressure::Normal
}

#[must_use]
const fn is_low_memory(total_mem: u64, avail_mem: u64) -> bool {
    if total_mem == 0 {
        return false;
    }
    let pct_floor = total_mem / 100 * LOW_MEM_PERCENT;
    let threshold = if total_mem >= LARGE_RAM_THRESHOLD {
        if pct_floor > LOW_MEM_FLOOR_BYTES {
            pct_floor
        } else {
            LOW_MEM_FLOOR_BYTES
        }
    } else {
        pct_floor
    };
    avail_mem < threshold
}

pub(crate) struct SystemMonitor {
    sys: Option<System>,
    sys_attempted: bool,
    last_sample: Option<Instant>,
    cpu_primed: bool,
    last_external_cpu: Option<f32>,
    cached: SystemPressure,
}

impl SystemMonitor {
    #[must_use]
    pub(crate) const fn new() -> Self {
        Self {
            sys: None,
            sys_attempted: false,
            last_sample: None,
            cpu_primed: false,
            last_external_cpu: None,
            cached: SystemPressure::Normal,
        }
    }

    pub(crate) fn pace_batch(
        &mut self,
        resources: IndexingResources,
        work_ms: u64,
        in_background: bool,
        use_gpu: bool,
        cancel: &AtomicBool,
    ) -> SystemPressure {
        if resources == IndexingResources::Max {
            self.cached = SystemPressure::Normal;
            return SystemPressure::Normal;
        }
        let pressure = self.sample(in_background, use_gpu);
        let rest = rest_duration(resources, pressure, work_ms, in_background);
        let measure_cpu_during_rest =
            in_background && !use_gpu && rest >= Duration::from_millis(200);
        if measure_cpu_during_rest && let Some(sys) = self.sys.as_mut() {
            sys.refresh_cpu_usage();
        }
        wait_interruptible(rest, cancel);
        if measure_cpu_during_rest
            && !cancel.load(Ordering::Relaxed)
            && let Some(sys) = self.sys.as_mut()
        {
            sys.refresh_cpu_usage();
            self.last_external_cpu = Some(sys.global_cpu_usage());
        }
        pressure
    }

    fn sample(&mut self, in_background: bool, use_gpu: bool) -> SystemPressure {
        let now = Instant::now();
        if self
            .last_sample
            .is_some_and(|prev| now.saturating_duration_since(prev) < SAMPLE_INTERVAL)
        {
            return self.cached;
        }
        self.last_sample = Some(now);
        if !self.sys_attempted {
            self.sys_attempted = true;
            self.sys = System::new_with_specifics(
                RefreshKind::nothing()
                    .with_memory(MemoryRefreshKind::nothing().with_ram())
                    .with_cpu(CpuRefreshKind::nothing().with_usage()),
            )
            .ok();
        }
        let (total_mem, avail_mem, cpu_usage) = if let Some(sys) = self.sys.as_mut() {
            sys.refresh_memory_specifics(MemoryRefreshKind::nothing().with_ram());
            let cpu = if !in_background {
                self.last_external_cpu = None;
                None
            } else if use_gpu {
                sys.refresh_cpu_usage();
                if self.cpu_primed {
                    Some(sys.global_cpu_usage())
                } else {
                    self.cpu_primed = true;
                    None
                }
            } else {
                self.last_external_cpu
            };
            (sys.total_memory(), sys.available_memory(), cpu)
        } else {
            (0, 0, None)
        };
        let (thermal, low_power) = detect_os_flags();
        self.cached = classify_pressure(HostSnapshot {
            thermal,
            low_power,
            total_mem,
            avail_mem,
            cpu_usage,
            in_background,
        });
        self.cached
    }
}

#[must_use]
fn detect_os_flags() -> (bool, bool) {
    #[cfg(target_os = "macos")]
    {
        use objc2_foundation::{NSProcessInfo, NSProcessInfoThermalState};
        let info = NSProcessInfo::processInfo();
        let thermal_state = info.thermalState();
        let thermal = thermal_state == NSProcessInfoThermalState::Serious
            || thermal_state == NSProcessInfoThermalState::Critical;
        (thermal, info.isLowPowerModeEnabled())
    }
    #[cfg(windows)]
    {
        use windows::System::Power::{EnergySaverStatus, PowerManager};
        let low_power = matches!(PowerManager::EnergySaverStatus(), Ok(EnergySaverStatus::On));
        (false, low_power)
    }
    #[cfg(all(not(target_os = "macos"), not(windows)))]
    {
        let low_power = std::fs::read_to_string("/sys/firmware/acpi/platform_profile")
            .ok()
            .is_some_and(|raw| raw.trim() == "low-power");
        (false, low_power)
    }
}

#[must_use]
pub(crate) fn rest_duration(
    resources: IndexingResources,
    pressure: SystemPressure,
    work_ms: u64,
    in_background: bool,
) -> Duration {
    if work_ms == 0 {
        return Duration::ZERO;
    }
    let ms = match (resources, pressure) {
        (IndexingResources::Max, _) => 0,
        (IndexingResources::Balanced, SystemPressure::Normal) if in_background => {
            let paced = work_ms.saturating_mul(65).div_ceil(100);
            let with_probe_floor = if work_ms >= 50 { paced.max(200) } else { paced };
            with_probe_floor.min(800)
        }
        (IndexingResources::Balanced, SystemPressure::Normal) => {
            work_ms.saturating_mul(35).div_ceil(100).min(500)
        }
        (IndexingResources::Balanced, SystemPressure::BusyCpu | SystemPressure::LowPower) => {
            work_ms.saturating_mul(150).div_ceil(100).min(1_200)
        }
        (IndexingResources::Balanced, SystemPressure::Thermal) => {
            work_ms.saturating_mul(250).div_ceil(100).min(2_000)
        }
        (IndexingResources::Balanced, SystemPressure::LowMemory) => {
            work_ms.saturating_mul(250).div_ceil(100).min(2_500)
        }
        (
            IndexingResources::Low,
            SystemPressure::Normal | SystemPressure::BusyCpu | SystemPressure::LowPower,
        ) => work_ms.saturating_mul(200).div_ceil(100).min(1_500),
        (IndexingResources::Low, SystemPressure::LowMemory | SystemPressure::Thermal) => {
            work_ms.saturating_mul(300).div_ceil(100).min(2_500)
        }
    };
    Duration::from_millis(ms)
}

pub(crate) fn wait_interruptible(duration: Duration, cancel: &AtomicBool) {
    if duration.is_zero() || cancel.load(Ordering::Relaxed) {
        return;
    }
    let deadline = Instant::now() + duration;
    let gate = (Mutex::new(()), Condvar::new());
    while !cancel.load(Ordering::Relaxed) {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        let guard = gate.0.lock().unwrap_or_else(PoisonError::into_inner);
        let _timeout = gate
            .1
            .wait_timeout(guard, remaining.min(WAIT_SLICE))
            .unwrap_or_else(PoisonError::into_inner);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budgets_scale_monotonically_from_low_to_max_for_every_core_count() {
        for cores in [1, 2, 4, 8, 12, 16, 32, 64] {
            for use_gpu in [true, false] {
                let low = ResourceBudget::for_machine(IndexingResources::Low, cores, use_gpu);
                let bal = ResourceBudget::for_machine(IndexingResources::Balanced, cores, use_gpu);
                let max = ResourceBudget::for_machine(IndexingResources::Max, cores, use_gpu);

                assert!(low.slots <= bal.slots && bal.slots <= max.slots);
                assert!(low.ctx_size <= bal.ctx_size && bal.ctx_size <= max.ctx_size);
                assert!(low.batch_size >= 4096 && bal.batch_size >= 4096 && max.batch_size >= 4096);
                assert_eq!(low.ctx_size, low.slots * 4096);
                assert_eq!(bal.ctx_size, bal.slots * 4096);
                assert_eq!(max.ctx_size, max.slots * 4096);
                assert!(low.decode_workers <= bal.decode_workers);
                assert!(bal.decode_workers <= max.decode_workers);
                assert!(low.prefetch_slots < bal.prefetch_slots);
                assert!(bal.prefetch_slots < max.prefetch_slots);
                assert!(low.text_pull_batch < bal.text_pull_batch);
                assert!(bal.text_pull_batch < max.text_pull_batch);
                assert!(low.media_pull_batch < bal.media_pull_batch);
                assert!(bal.media_pull_batch < max.media_pull_batch);
                assert!(low.video_pipeline_window < bal.video_pipeline_window);
                assert!(bal.video_pipeline_window < max.video_pipeline_window);
                assert!(low.idle_timeout < bal.idle_timeout);
                assert!(bal.idle_timeout < max.idle_timeout);
                assert!(low.passage_batch_size <= bal.passage_batch_size);
                assert!(bal.passage_batch_size <= max.passage_batch_size);
                assert!(low.actor_media_batch_size <= bal.actor_media_batch_size);
                assert!(bal.actor_media_batch_size <= max.actor_media_batch_size);
                assert!(low.max_request_tokens < bal.max_request_tokens);
                assert!(bal.max_request_tokens < max.max_request_tokens);
                assert!(low.low_process_priority);
                assert!(!bal.low_process_priority && !max.low_process_priority);
                assert!(low.disable_polling && bal.disable_polling && !max.disable_polling);
                assert_eq!(low.decode_workers, 1);
                assert_eq!(low.prefetch_slots, 0);
                assert_eq!(low.ffmpeg_threads, Some(1));
                assert_eq!(max.ffmpeg_threads, None);
                if !use_gpu {
                    let lt = low.server_threads.unwrap();
                    let bt = bal.server_threads.unwrap();
                    let mt = max.server_threads.unwrap();
                    assert!(lt <= bt && bt <= mt, "cores={cores}: {lt} <= {bt} <= {mt}");
                }
            }
        }
    }

    #[test]
    fn pressure_classification_prioritizes_thermal_then_memory_then_power_then_cpu() {
        let gib = 1024 * 1024 * 1024_u64;
        assert_eq!(
            classify_pressure(HostSnapshot {
                thermal: true,
                low_power: true,
                total_mem: 16 * gib,
                avail_mem: 512 * 1024 * 1024,
                cpu_usage: Some(95.0),
                in_background: true,
            }),
            SystemPressure::Thermal
        );
        assert_eq!(
            classify_pressure(HostSnapshot {
                thermal: false,
                low_power: true,
                total_mem: 16 * gib,
                avail_mem: gib,
                cpu_usage: Some(95.0),
                in_background: true,
            }),
            SystemPressure::LowMemory
        );
        assert_eq!(
            classify_pressure(HostSnapshot {
                thermal: false,
                low_power: true,
                total_mem: 16 * gib,
                avail_mem: 8 * gib,
                cpu_usage: Some(95.0),
                in_background: true,
            }),
            SystemPressure::LowPower
        );
        assert_eq!(
            classify_pressure(HostSnapshot {
                thermal: false,
                low_power: false,
                total_mem: 16 * gib,
                avail_mem: 8 * gib,
                cpu_usage: Some(82.0),
                in_background: true,
            }),
            SystemPressure::BusyCpu
        );
        assert_eq!(
            classify_pressure(HostSnapshot {
                thermal: false,
                low_power: false,
                total_mem: 16 * gib,
                avail_mem: 8 * gib,
                cpu_usage: Some(82.0),
                in_background: false,
            }),
            SystemPressure::Normal
        );
    }

    #[test]
    fn rest_duration_respects_resource_tier_and_system_pressure() {
        for resources in IndexingResources::ALL {
            for pressure in [
                SystemPressure::Normal,
                SystemPressure::BusyCpu,
                SystemPressure::LowPower,
                SystemPressure::LowMemory,
                SystemPressure::Thermal,
            ] {
                for in_bg in [false, true] {
                    assert_eq!(rest_duration(resources, pressure, 0, in_bg), Duration::ZERO);
                }
            }
        }
        assert_eq!(
            rest_duration(
                IndexingResources::Max,
                SystemPressure::LowMemory,
                1_000,
                true
            ),
            Duration::ZERO
        );
        let foreground_bal = rest_duration(
            IndexingResources::Balanced,
            SystemPressure::Normal,
            400,
            false,
        );
        let background_bal = rest_duration(
            IndexingResources::Balanced,
            SystemPressure::Normal,
            400,
            true,
        );
        let bg_probe = rest_duration(
            IndexingResources::Balanced,
            SystemPressure::Normal,
            100,
            true,
        );
        let busy_bal = rest_duration(
            IndexingResources::Balanced,
            SystemPressure::BusyCpu,
            400,
            true,
        );
        let mem_bal = rest_duration(
            IndexingResources::Balanced,
            SystemPressure::LowMemory,
            400,
            true,
        );
        assert!(foreground_bal > Duration::ZERO);
        assert!(background_bal > foreground_bal);
        assert!(bg_probe >= Duration::from_millis(200));
        assert!(background_bal < busy_bal && busy_bal < mem_bal);

        let low_norm = rest_duration(IndexingResources::Low, SystemPressure::Normal, 400, false);
        let low_mem = rest_duration(
            IndexingResources::Low,
            SystemPressure::LowMemory,
            400,
            false,
        );
        assert!(low_norm > background_bal);
        assert!(low_mem > low_norm);
        assert!(
            rest_duration(IndexingResources::Low, SystemPressure::Normal, 10_000, true)
                <= Duration::from_millis(1_500)
        );
    }

    #[test]
    fn interruptible_wait_exits_promptly_on_cancel() {
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        let trigger = std::sync::Arc::clone(&cancel);
        let started = Instant::now();
        let handle = std::thread::spawn(move || {
            wait_interruptible(Duration::from_secs(5), &cancel);
        });
        wait_interruptible(Duration::from_millis(30), &AtomicBool::new(false));
        trigger.store(true, Ordering::Relaxed);
        handle.join().unwrap();
        assert!(started.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn system_pressure_labels_are_honest_and_quiet_when_normal() {
        assert_eq!(SystemPressure::Normal.label(), None);
        assert_eq!(SystemPressure::BusyCpu.label(), Some("System busy"));
        assert_eq!(SystemPressure::LowMemory.label(), Some("Low memory"));
        assert!(SystemPressure::LowPower.label().is_some());
        assert_eq!(SystemPressure::Thermal.label(), Some("Thermal limit"));
    }
}
