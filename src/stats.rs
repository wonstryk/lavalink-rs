//! Node statistics, read from /proc on Linux. Other platforms report zeros.

use std::time::Instant;

use crate::app::AppState;
use crate::protocol::{Cpu, Memory, Stats};

/// Previous process CPU reading, used to compute load between samples.
#[derive(Default)]
pub struct CpuSample {
    previous: Option<(Instant, u64)>,
}

pub async fn snapshot(app: &AppState) -> Stats {
    let sessions: Vec<_> = app.sessions.read().await.values().cloned().collect();

    let mut players = 0usize;
    let mut playing_players = 0usize;
    for session in &sessions {
        for (_, player) in session.players() {
            let mut player = player.lock().await;
            player.sync();
            players += 1;
            if player.is_playing() {
                playing_players += 1;
            }
        }
    }

    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    let process_load = process_cpu_load(app, cores);
    let system_load = (load_average() / cores as f64).clamp(0.0, 1.0);

    let (total, available) = meminfo_bytes();
    let rss = rss_bytes();

    Stats {
        players,
        playing_players,
        uptime: app.started.elapsed().as_millis() as i64,
        memory: Memory {
            free: available,
            used: rss,
            allocated: rss,
            reservable: total,
        },
        cpu: Cpu {
            cores,
            system_load,
            lavalink_load: process_load,
        },
        frame_stats: None,
    }
}

/// Fraction of one core's capacity used by this process since the last sample.
fn process_cpu_load(app: &AppState, cores: usize) -> f64 {
    let Some(ticks) = process_cpu_ticks() else {
        return 0.0;
    };
    let now = Instant::now();
    let Ok(mut sample) = app.cpu.lock() else {
        return 0.0;
    };
    let load = match sample.previous {
        Some((at, previous_ticks)) => {
            let elapsed = now.duration_since(at).as_secs_f64();
            if elapsed > 0.0 {
                // Linux reports CPU time in clock ticks, and USER_HZ is 100 on mainstream kernels.
                let cpu_seconds = ticks.saturating_sub(previous_ticks) as f64 / 100.0;
                (cpu_seconds / elapsed / cores as f64).clamp(0.0, 1.0)
            } else {
                0.0
            }
        }
        None => 0.0,
    };
    sample.previous = Some((now, ticks));
    load
}

fn process_cpu_ticks() -> Option<u64> {
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    // Fields after the parenthesised command name. utime and stime are fields 14 and 15.
    let rest = &stat[stat.rfind(')')? + 2..];
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let utime: u64 = fields.get(11)?.parse().ok()?;
    let stime: u64 = fields.get(12)?.parse().ok()?;
    Some(utime + stime)
}

fn load_average() -> f64 {
    std::fs::read_to_string("/proc/loadavg")
        .ok()
        .and_then(|text| text.split_whitespace().next()?.parse().ok())
        .unwrap_or(0.0)
}

fn rss_bytes() -> u64 {
    proc_status_kb("/proc/self/status", "VmRSS:") * 1024
}

fn meminfo_bytes() -> (u64, u64) {
    let total = proc_status_kb("/proc/meminfo", "MemTotal:") * 1024;
    let available = proc_status_kb("/proc/meminfo", "MemAvailable:") * 1024;
    (total, available)
}

fn proc_status_kb(path: &str, key: &str) -> u64 {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| {
            text.lines()
                .find(|line| line.starts_with(key))
                .and_then(|line| line.split_whitespace().nth(1)?.parse().ok())
        })
        .unwrap_or(0)
}
