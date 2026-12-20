//! Read the fetcher's existing progress without moving its stderr cursor.
//! SoundCloud runs with --no-progress, but yt-dlp writes a fragment journal.
use std::{
    fs::{self, File},
    os::unix::fs::FileExt,
    path::Path,
    time::{Duration, Instant},
};

pub fn tail(log: &File) -> std::io::Result<String> {
    let mut buf = [0; 8192];
    let offset = log.metadata()?.len().saturating_sub(buf.len() as u64);
    let n = log.read_at(&mut buf, offset)?;
    Ok(String::from_utf8_lossy(&buf[..n]).into_owned())
}

fn clock(secs: u64) -> String {
    format!("{}:{:02}", secs / 60, secs % 60)
}

fn estimate(left: f64, speed: f64) -> String {
    if left > 0. && speed > 0. {
        format!(" · ETA {}", clock((left / speed).ceil() as u64))
    } else {
        String::new()
    }
}

#[derive(Default)]
struct Local {
    bytes: u64,
    fragments: Option<(u64, u64)>,
}
impl Local {
    fn sample(&mut self, dir: &Path, nested: bool) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if kind.is_dir() && !nested {
                self.sample(&path, true);
            } else if kind.is_file() {
                let size = entry.metadata().map_or(0, |m| m.len());
                if path.extension().is_some_and(|s| s == "ytdl") {
                    if size < 65536
                        && let Ok(data) = fs::read(&path)
                        && let Ok(j) = serde_json::from_slice::<serde_json::Value>(&data)
                        && let (Some(i), Some(n)) = (
                            j["downloader"]["current_fragment"]["index"].as_u64(),
                            j["downloader"]["fragment_count"].as_u64(),
                        )
                        && n > 0
                        && i <= n
                    {
                        self.fragments = Some((i, n));
                    }
                } else {
                    self.bytes = self.bytes.max(size);
                }
            }
        }
    }
}

pub struct Meter {
    start: Instant,
    changed: Instant,
    sampled: Instant,
    bytes: u64,
    mark: String,
    speed: f64,
    text: String,
    pub complete: bool,
}

impl Meter {
    pub fn new() -> Self {
        let now = Instant::now();
        Self {
            start: now,
            changed: now,
            sampled: now,
            bytes: 0,
            mark: String::new(),
            speed: 0.,
            text: "Connecting".into(),
            complete: false,
        }
    }
    pub fn idle(&self) -> Duration {
        self.changed.elapsed()
    }
    pub fn stop_due(&self, has_backup: bool) -> Option<crate::remote::Stop> {
        use crate::remote::Stop;
        if self.complete {
            return None;
        }
        if self.mark.starts_with("queued") {
            let position = self
                .mark
                .strip_prefix("queued at position ")
                .and_then(|n| n.parse().ok());
            return (self.idle() >= Duration::from_secs(120)).then_some(Stop::Queued(position));
        }
        (has_backup && self.idle() >= Duration::from_secs(180)).then_some(Stop::Stalled)
    }
    pub fn status(&self) -> String {
        if self.idle().as_secs() >= 15 && !self.complete {
            format!("{} · idle {}", self.text, clock(self.idle().as_secs()))
        } else {
            self.text.clone()
        }
    }
    pub fn update(&mut self, log: &File, dir: &Path, peer: bool) {
        if self.sampled.elapsed() < Duration::from_millis(450) {
            return;
        }
        let elapsed = self.sampled.elapsed().as_secs_f64();
        self.sampled = Instant::now();
        if peer {
            if let Ok(log) = tail(log) {
                self.soulseek(&log)
            }
            return;
        }
        let mut local = Local::default();
        local.sample(dir, false);
        let bytes = local.bytes.max(self.bytes);
        let delta = (bytes - self.bytes) as f64 / elapsed;
        if bytes > self.bytes {
            self.changed = Instant::now()
        }
        self.speed = if self.speed == 0. {
            delta
        } else {
            0.65 * self.speed + 0.35 * delta
        };
        self.bytes = bytes;
        if bytes == 0 {
            return;
        }
        let mut progress = format!("{:.1} MiB", bytes as f64 / 1048576.);
        let mut eta = String::new();
        if let Some((i, n)) = local.fragments {
            progress = format!("{:.0}% · {progress}", 100. * i as f64 / n as f64);
            if i > 0 && self.idle().as_secs() < 15 {
                eta = estimate(
                    (n - i) as f64,
                    i as f64 / self.start.elapsed().as_secs_f64(),
                );
            }
        }
        self.text = format!("{progress} · {:.0} KiB/s{eta}", self.speed / 1024.);
    }
    fn soulseek(&mut self, log: &str) {
        for line in log
            .lines()
            .rev()
            .filter_map(|l| l.trim().strip_prefix("soulseek: "))
        {
            if line == "complete" {
                self.complete = true;
                self.text = "100% · downloading from slskd".into();
                break;
            }
            if line.starts_with("queued") {
                if self.mark != line {
                    self.changed = Instant::now();
                    self.mark = line.to_owned();
                }
                self.text = match line
                    .strip_prefix("queued at position ")
                    .and_then(|p| p.parse::<u64>().ok())
                {
                    Some(n) => format!("Peer queue #{n}"),
                    None => "In peer queue".into(),
                };
                break;
            }
            // 73% (14.2 of 20.5 MiB) at 90 KiB/s
            let Some((pct, rest)) = line.split_once("% (") else {
                continue;
            };
            let Some((done, rest)) = rest.split_once(" of ") else {
                continue;
            };
            let Some((total, rate)) = rest.split_once(" MiB) at ") else {
                continue;
            };
            let (Ok(percent), Ok(mib), Ok(size), Ok(kib)) = (
                pct.parse::<u64>(),
                done.parse::<f64>(),
                total.parse::<f64>(),
                rate.trim_end_matches(" KiB/s").parse::<f64>(),
            ) else {
                continue;
            };
            let mark = format!("{percent}:{done}");
            if self.mark != mark {
                self.mark = mark;
                self.changed = Instant::now();
            }
            let eta = estimate((size - mib) * 1024., kib);
            self.text = format!("{percent}% · {kib:.0} KiB/s{eta} · {mib:.1}/{size:.1} MiB");
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn two_minutes_for_stationary_queues_only() {
        use crate::remote::Stop;
        let mut meter = Meter::new();
        meter.soulseek("soulseek: queued at position 678");
        meter.changed -= Duration::from_secs(119);
        assert_eq!(meter.stop_due(true), None);
        meter.soulseek("soulseek: queued at position 678");
        meter.changed -= Duration::from_secs(1);
        assert_eq!(meter.stop_due(false), Some(Stop::Queued(Some(678))));
        assert_eq!(meter.stop_due(true), Some(Stop::Queued(Some(678))));
        meter.soulseek("soulseek: queued at position 677");
        assert_eq!(meter.stop_due(true), None);
        meter.soulseek("soulseek: queued");
        meter.changed -= Duration::from_secs(120);
        assert_eq!(meter.stop_due(false), Some(Stop::Queued(None)));
        meter.soulseek("soulseek: 1% (0.1 of 11.0 MiB) at 15 KiB/s");
        meter.changed -= Duration::from_secs(120);
        assert_eq!(meter.stop_due(true), None);
        meter.changed -= Duration::from_secs(60);
        assert_eq!(meter.stop_due(false), None);
        assert_eq!(meter.stop_due(true), Some(Stop::Stalled));
        meter.soulseek("soulseek: complete");
        assert_eq!(meter.stop_due(true), None);
    }
    #[test]
    fn reads_peer_progress_and_fragment_journal() {
        let mut meter = Meter::new();
        meter.soulseek("soulseek: queued at position 12");
        assert_eq!(meter.status(), "Peer queue #12");
        meter.soulseek("soulseek: queued\nsoulseek: 50% (5.0 of 10.0 MiB) at 80 KiB/s");
        assert!(meter.status().contains("ETA 1:04"));
        let old = meter.changed;
        meter.soulseek("soulseek: 50% (5.0 of 10.0 MiB) at 20 KiB/s");
        assert_eq!(old, meter.changed);
        let dir = tempfile::tempdir().unwrap();
        let stage = dir.path().join(".rr-123");
        fs::create_dir(&stage).unwrap();
        fs::write(stage.join("audio.part"), vec![0; 65536]).unwrap();
        fs::write(
            stage.join("audio.ytdl"),
            r#"{"downloader":{"current_fragment":{"index":12},"fragment_count":48}}"#,
        )
        .unwrap();
        meter.sampled -= Duration::from_secs(1);
        meter.update(&tempfile::tempfile().unwrap(), dir.path(), false);
        assert!(meter.status().starts_with("25% · 0.1 MiB · "));
    }
}
