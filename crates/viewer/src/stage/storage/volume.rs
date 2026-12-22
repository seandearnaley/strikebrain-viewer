//! Cross-platform volume/partition space stats using `fs2`.

use std::path::Path;

/// Capacity and free space of the mounted volume containing a scanned folder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct VolumeInfo {
    /// Total bytes on the volume.
    pub(super) total: u64,
    /// Unallocated bytes reported by the filesystem.
    pub(super) free: u64,
    /// Bytes available to the current user (accounting for reserved space / quotas).
    pub(super) available: u64,
    /// Allocation block size in bytes, when reported.
    pub(super) allocation_granularity: u64,
}

impl VolumeInfo {
    /// Queries the volume holding `path`. Returns `None` if unavailable or zero-sized.
    pub(super) fn query(path: &Path) -> Option<Self> {
        let stats = fs2::statvfs(path).ok()?;
        let total = stats.total_space();
        if total == 0 {
            return None;
        }
        Some(Self {
            total,
            free: stats.free_space().min(total),
            available: stats.available_space().min(total),
            allocation_granularity: stats.allocation_granularity(),
        })
    }

    /// Bytes occupied across the entire volume (`total - available`, clamped).
    pub(super) const fn used(self) -> u64 {
        self.total.saturating_sub(self.available)
    }

    /// Bytes occupied outside the scanned folder.
    pub(super) const fn other_used(self, folder_bytes: u64) -> u64 {
        self.used().saturating_sub(folder_bytes)
    }

    /// Percentage of the volume currently available (`0.0..=100.0`).
    #[expect(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        reason = "display percentage over byte counts only needs ~0.1% accuracy"
    )]
    pub(super) fn free_percent(self) -> f32 {
        if self.total == 0 {
            0.0
        } else {
            ((self.available as f64 / self.total as f64) * 100.0) as f32
        }
    }
}

#[cfg(test)]
mod tests {
    use super::VolumeInfo;

    #[test]
    fn computes_volume_used_and_other_used_without_underflow() {
        let info = VolumeInfo {
            total: 1000,
            free: 450,
            available: 400,
            allocation_granularity: 4096,
        };
        assert_eq!(info.used(), 600);
        assert_eq!(info.other_used(250), 350);
        assert_eq!(info.other_used(900), 0);
        assert!((info.free_percent() - 40.0).abs() < 0.01);
    }

    #[test]
    fn queries_real_volume_for_temp_dir() {
        let dir = tempfile::tempdir().unwrap();
        let info = VolumeInfo::query(dir.path()).expect("temp dir volume stats");
        assert!(info.total > 0);
        assert!(info.available <= info.total);
    }
}
