//! 性能基准纯函数（跨平台，可在非 Windows 主机上单测）。

use std::time::Duration;

/// 把进程 CPU 时间（user + kernel，累加所有线程）折算为整机总 CPU 占用百分比。
///
/// 公式：`cpu_time / wall * 100 / logical_cpus`。当 `wall` 为零或 `logical_cpus` 为零时返回 `0.0`。
pub fn cpu_total_percent(cpu_time: Duration, wall: Duration, logical_cpus: u32) -> f64 {
    if wall.is_zero() || logical_cpus == 0 {
        return 0.0;
    }
    (cpu_time.as_secs_f64() / wall.as_secs_f64()) * 100.0 / logical_cpus as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_percent_scales_by_logical_cpus() {
        let pct = cpu_total_percent(Duration::from_millis(100), Duration::from_millis(1000), 8);
        assert!((pct - 1.25).abs() < 1e-9);
        assert_eq!(cpu_total_percent(Duration::ZERO, Duration::ZERO, 8), 0.0);
    }
}
