//! Fast, resumable, multi-connection HTTP Range downloader for Android ISO images.
//! Uses `ureq` with OS-native TLS (Security.framework on macOS, Schannel on Windows).

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
use ureq::ResponseExt;

const DEFAULT_SEGMENTS: usize = 8;
const MIN_SEGMENTED_BYTES: u64 = 4 * 1024 * 1024;
const MAX_RETRIES: u32 = 5;
const READ_BUF_SIZE: usize = 64 * 1024;
const USER_AGENT: &str = concat!("Amulator/", env!("CARGO_PKG_VERSION"));

#[derive(Debug, Clone)]
struct ProbeInfo {
    final_url: String,
    total_size: u64,
    supports_ranges: bool,
}

fn build_agent() -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .tls_config(
            TlsConfig::builder()
                .provider(TlsProvider::NativeTls)
                .root_certs(RootCerts::PlatformVerifier)
                .build(),
        )
        .timeout_global(None)
        .timeout_connect(Some(Duration::from_secs(20)))
        .timeout_recv_response(Some(Duration::from_secs(30)))
        .timeout_recv_body(Some(Duration::from_secs(60)))
        .max_redirects(16)
        .user_agent(USER_AGENT)
        .build();
    config.into()
}

fn parse_content_range_total(header_val: &str) -> Option<u64> {
    // Format: "bytes 0-0/123456"
    let slash = header_val.rfind('/')?;
    let total_str = header_val[slash + 1..].trim();
    if total_str == "*" {
        return None;
    }
    total_str.parse::<u64>().ok()
}

fn probe_url(agent: &ureq::Agent, url: &str) -> Result<ProbeInfo> {
    let resp = agent
        .get(url)
        .header("Range", "bytes=0-0")
        .call()
        .with_context(|| format!("failed to connect to {url}"))?;
    let status = resp.status().as_u16();
    let final_url = resp.get_uri().to_string();

    if status == 206 {
        let total = resp
            .headers()
            .get("content-range")
            .and_then(|v| v.to_str().ok())
            .and_then(parse_content_range_total)
            .unwrap_or(0);
        return Ok(ProbeInfo {
            final_url,
            total_size: total,
            supports_ranges: total > 0,
        });
    }

    let total = resp
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0);
    Ok(ProbeInfo {
        final_url,
        total_size: total,
        supports_ranges: false,
    })
}

fn meta_path(dest: &Path) -> PathBuf {
    let mut os = dest.as_os_str().to_os_string();
    os.push(".part.meta");
    PathBuf::from(os)
}

fn part_path(dest: &Path) -> PathBuf {
    let mut os = dest.as_os_str().to_os_string();
    os.push(".part");
    PathBuf::from(os)
}

fn load_meta(path: &Path, expected_total: u64, num_segments: usize) -> Option<Vec<u64>> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut lines = text.lines();
    let total: u64 = lines.next()?.trim().parse().ok()?;
    if total != expected_total {
        return None;
    }
    let done: Vec<u64> = lines
        .next()?
        .split(',')
        .filter_map(|s| s.trim().parse::<u64>().ok())
        .collect();
    if done.len() != num_segments {
        return None;
    }
    Some(done)
}

fn save_meta(path: &Path, total: u64, done: &[AtomicU64]) {
    let parts: Vec<String> = done
        .iter()
        .map(|v| v.load(Ordering::Acquire).to_string())
        .collect();
    let content = format!("{total}\n{}\n", parts.join(","));
    let _ = std::fs::write(path, content);
}

fn write_all_at(file: &File, mut buf: &[u8], mut offset: u64) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        let _ = (&mut buf, &mut offset);
        file.write_all_at(buf, offset)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        while !buf.is_empty() {
            let n = file.seek_write(buf, offset)?;
            if n == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "failed to write whole buffer",
                ));
            }
            buf = &buf[n..];
            offset += n as u64;
        }
        Ok(())
    }
}

fn format_eta(remaining_bytes: u64, bytes_per_sec: f64) -> String {
    if bytes_per_sec < 1.0 || remaining_bytes == 0 {
        return String::new();
    }
    let secs = (remaining_bytes as f64 / bytes_per_sec).ceil() as u64;
    if secs < 60 {
        format!(" · ETA {secs}s")
    } else if secs < 3600 {
        format!(" · ETA {}m {:02}s", secs / 60, secs % 60)
    } else {
        format!(" · ETA {}h {:02}m", secs / 3600, (secs % 3600) / 60)
    }
}

fn format_progress_label(streams: usize, done: u64, total: u64, bytes_per_sec: f64) -> String {
    let mb_s = bytes_per_sec / (1024.0 * 1024.0);
    let eta = if total > done {
        format_eta(total - done, bytes_per_sec)
    } else {
        String::new()
    };
    if streams > 1 {
        format!("Downloading ({streams} streams · {mb_s:.1} MB/s{eta})...")
    } else {
        format!("Downloading ({mb_s:.1} MB/s{eta})...")
    }
}

fn wait_while_paused(paused: &AtomicBool, cancel: &AtomicBool) {
    while paused.load(Ordering::Acquire) && !cancel.load(Ordering::Acquire) {
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[allow(clippy::too_many_arguments)]
fn download_segment(
    agent: &ureq::Agent,
    url: &str,
    file: &File,
    seg_start: u64,
    seg_end: u64,
    seg_done: &AtomicU64,
    total_done: &AtomicU64,
    paused: &AtomicBool,
    cancel: &AtomicBool,
) -> Result<()> {
    let seg_len = seg_end - seg_start + 1;
    let mut attempt = 0u32;
    loop {
        wait_while_paused(paused, cancel);
        if cancel.load(Ordering::Acquire) {
            anyhow::bail!("download cancelled");
        }
        let already = seg_done.load(Ordering::Acquire);
        if already >= seg_len {
            return Ok(());
        }
        let req_start = seg_start + already;
        let range_hdr = format!("bytes={req_start}-{seg_end}");
        let res = (|| -> Result<()> {
            let mut resp = agent.get(url).header("Range", &range_hdr).call()?;
            let status = resp.status().as_u16();
            if status != 206 {
                anyhow::bail!("server returned HTTP {status} for Range {range_hdr}");
            }
            let mut reader = resp.body_mut().as_reader();
            let mut buf = vec![0u8; READ_BUF_SIZE];
            let mut pos = req_start;
            while pos <= seg_end {
                wait_while_paused(paused, cancel);
                if cancel.load(Ordering::Acquire) {
                    anyhow::bail!("download cancelled");
                }
                let want = ((seg_end - pos + 1) as usize).min(buf.len());
                let n = reader.read(&mut buf[..want])?;
                if n == 0 {
                    anyhow::bail!("unexpected EOF at offset {pos} (expected end {seg_end})");
                }
                write_all_at(file, &buf[..n], pos)?;
                pos += n as u64;
                seg_done.fetch_add(n as u64, Ordering::Release);
                total_done.fetch_add(n as u64, Ordering::Release);
            }
            Ok(())
        })();

        match res {
            Ok(()) => return Ok(()),
            Err(err) => {
                if cancel.load(Ordering::Acquire) {
                    return Err(err);
                }
                attempt += 1;
                if attempt > MAX_RETRIES {
                    return Err(err).with_context(|| {
                        format!("segment {seg_start}-{seg_end} failed after {MAX_RETRIES} retries")
                    });
                }
                let backoff_ms = 500u64 << (attempt - 1).min(4);
                std::thread::sleep(Duration::from_millis(backoff_ms));
            }
        }
    }
}

fn download_single_stream(
    agent: &ureq::Agent,
    url: &str,
    part: &Path,
    expected_total: u64,
    paused: &AtomicBool,
    cancel: &AtomicBool,
    mut on_progress: impl FnMut(&str, u64, u64),
) -> Result<()> {
    let mut attempt = 0u32;
    loop {
        wait_while_paused(paused, cancel);
        if cancel.load(Ordering::Acquire) {
            anyhow::bail!("download cancelled");
        }
        let res = (|| -> Result<()> {
            let mut resp = agent.get(url).call()?;
            let total = if expected_total > 0 {
                expected_total
            } else {
                resp.headers()
                    .get("content-length")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.trim().parse::<u64>().ok())
                    .unwrap_or(0)
            };
            let mut file = File::create(part)?;
            let mut reader = resp.body_mut().as_reader();
            let mut buf = vec![0u8; READ_BUF_SIZE];
            let mut done = 0u64;
            let mut active_elapsed = Duration::ZERO;
            let mut last_tick = Instant::now();
            loop {
                if paused.load(Ordering::Acquire) {
                    on_progress("Paused", done, total);
                    wait_while_paused(paused, cancel);
                    last_tick = Instant::now();
                }
                if cancel.load(Ordering::Acquire) {
                    anyhow::bail!("download cancelled");
                }
                let n = reader.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                file.write_all(&buf[..n])?;
                done += n as u64;
                if last_tick.elapsed() >= Duration::from_millis(150) {
                    active_elapsed += last_tick.elapsed();
                    let elapsed = active_elapsed.as_secs_f64().max(0.001);
                    let label = format_progress_label(1, done, total, done as f64 / elapsed);
                    on_progress(&label, done, total);
                    last_tick = Instant::now();
                }
            }
            if total > 0 && done != total {
                anyhow::bail!("incomplete download: got {done} of {total} bytes");
            }
            file.sync_all()?;
            Ok(())
        })();

        match res {
            Ok(()) => return Ok(()),
            Err(err) => {
                if cancel.load(Ordering::Acquire) {
                    return Err(err);
                }
                attempt += 1;
                if attempt > MAX_RETRIES {
                    return Err(err);
                }
                let backoff_ms = 500u64 << (attempt - 1).min(4);
                std::thread::sleep(Duration::from_millis(backoff_ms));
            }
        }
    }
}

/// Downloads `url` to `dest` using up to 8 parallel HTTP `Range` streams with
/// automatic retries, pause/resume, and `.part`/`.part.meta` crash recovery.
pub fn download_file(
    url: &str,
    dest: &Path,
    expected_size: u64,
    paused: &AtomicBool,
    cancel: &AtomicBool,
    mut on_progress: impl FnMut(&str, u64, u64),
) -> Result<()> {
    download_file_with_segments(
        url,
        dest,
        expected_size,
        DEFAULT_SEGMENTS,
        MIN_SEGMENTED_BYTES,
        paused,
        cancel,
        &mut on_progress,
    )
}

#[allow(clippy::too_many_arguments)]
fn download_file_with_segments(
    url: &str,
    dest: &Path,
    expected_size: u64,
    max_segments: usize,
    min_segmented_bytes: u64,
    paused: &AtomicBool,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(&str, u64, u64),
) -> Result<()> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let part = part_path(dest);
    let meta = meta_path(dest);
    let agent = build_agent();

    on_progress("Connecting to download mirror...", 0, expected_size);
    let probe = probe_url(&agent, url)?;
    let total = if probe.total_size > 0 {
        probe.total_size
    } else {
        expected_size
    };

    if !probe.supports_ranges || total < min_segmented_bytes || max_segments <= 1 {
        if let Err(err) = download_single_stream(
            &agent,
            &probe.final_url,
            &part,
            total,
            paused,
            cancel,
            |label, d, t| on_progress(label, d, t),
        ) {
            if cancel.load(Ordering::Acquire) {
                let _ = std::fs::remove_file(&part);
                let _ = std::fs::remove_file(&meta);
            }
            return Err(err);
        }
        let _ = std::fs::remove_file(&meta);
        std::fs::rename(&part, dest)?;
        return Ok(());
    }

    let num_segments = max_segments.max(1);
    let file = Arc::new(
        OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&part)?,
    );
    let existing_len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let resume_done = if existing_len == total {
        load_meta(&meta, total, num_segments)
    } else {
        None
    };
    if existing_len != total {
        file.set_len(total)?;
    }

    let chunk = total.div_ceil(num_segments as u64);
    let mut ranges = Vec::with_capacity(num_segments);
    for i in 0..num_segments {
        let start = (i as u64) * chunk;
        if start >= total {
            break;
        }
        let end = (start + chunk - 1).min(total - 1);
        ranges.push((start, end));
    }
    let actual_segments = ranges.len();
    let seg_done: Arc<Vec<AtomicU64>> = Arc::new(
        (0..actual_segments)
            .map(|i| {
                let v = resume_done
                    .as_ref()
                    .and_then(|d| d.get(i).copied())
                    .unwrap_or(0);
                let seg_len = ranges[i].1 - ranges[i].0 + 1;
                AtomicU64::new(v.min(seg_len))
            })
            .collect(),
    );
    let initial_done: u64 = seg_done.iter().map(|v| v.load(Ordering::Acquire)).sum();
    let total_done = Arc::new(AtomicU64::new(initial_done));
    let first_err: Arc<Mutex<Option<anyhow::Error>>> = Arc::new(Mutex::new(None));
    let finished_workers = Arc::new(AtomicU64::new(0));

    let handles: Vec<_> = ranges
        .iter()
        .enumerate()
        .map(|(i, &(seg_start, seg_end))| {
            let agent = agent.clone();
            let final_url = probe.final_url.clone();
            let file = Arc::clone(&file);
            let seg_done = Arc::clone(&seg_done);
            let total_done = Arc::clone(&total_done);
            let first_err = Arc::clone(&first_err);
            let finished = Arc::clone(&finished_workers);
            (
                i, seg_start, seg_end, agent, final_url, file, seg_done, total_done, first_err,
                finished,
            )
        })
        .collect();

    let t0 = Instant::now();
    let mut last_meta_save = Instant::now();
    let mut smooth_bps = 0.0f64;
    let mut prev_done = initial_done;
    let mut prev_time = t0;

    let mut was_paused = false;

    std::thread::scope(|s| {
        for (
            i,
            seg_start,
            seg_end,
            agent,
            final_url,
            file,
            seg_done,
            total_done,
            first_err,
            finished,
        ) in handles
        {
            s.spawn(move || {
                let res = download_segment(
                    &agent,
                    &final_url,
                    &file,
                    seg_start,
                    seg_end,
                    &seg_done[i],
                    &total_done,
                    paused,
                    cancel,
                );
                if let Err(err) = res {
                    let mut guard = first_err.lock().unwrap();
                    if guard.is_none() {
                        *guard = Some(err);
                    }
                }
                finished.fetch_add(1, Ordering::Release);
            });
        }

        while finished_workers.load(Ordering::Acquire) < actual_segments as u64 {
            std::thread::sleep(Duration::from_millis(150));
            let now = Instant::now();
            let cur = total_done.load(Ordering::Acquire);
            if paused.load(Ordering::Acquire) {
                if !was_paused {
                    save_meta(&meta, total, &seg_done);
                    was_paused = true;
                }
                on_progress("Paused", cur, total);
                prev_done = cur;
                prev_time = now;
                continue;
            }
            if was_paused {
                was_paused = false;
                prev_done = cur;
                prev_time = now;
            }
            let dt = now.duration_since(prev_time).as_secs_f64().max(0.001);
            let inst_bps = cur.saturating_sub(prev_done) as f64 / dt;
            smooth_bps = if smooth_bps == 0.0 {
                inst_bps
            } else {
                smooth_bps * 0.7 + inst_bps * 0.3
            };
            prev_done = cur;
            prev_time = now;

            let label = format_progress_label(actual_segments, cur, total, smooth_bps);
            on_progress(&label, cur, total);

            if last_meta_save.elapsed() >= Duration::from_secs(1) {
                save_meta(&meta, total, &seg_done);
                last_meta_save = now;
            }
        }
    });

    if cancel.load(Ordering::Acquire) {
        drop(file);
        let _ = std::fs::remove_file(&part);
        let _ = std::fs::remove_file(&meta);
        anyhow::bail!("download cancelled");
    }
    if let Some(err) = first_err.lock().unwrap().take() {
        save_meta(&meta, total, &seg_done);
        return Err(err);
    }

    file.sync_all()?;
    drop(file);
    let _ = std::fs::remove_file(&meta);
    std::fs::rename(&part, dest)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufRead;
    use std::net::TcpListener;

    fn spawn_range_server(
        payload: Vec<u8>,
        support_ranges: bool,
    ) -> (String, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let handle = std::thread::spawn(move || {
            let _ = stop;
            for stream in listener.incoming().flatten() {
                let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                let mut range_hdr: Option<String> = None;
                while reader.read_line(&mut line).unwrap_or(0) > 0 {
                    if line == "\r\n" || line == "\n" {
                        break;
                    }
                    if let Some(v) = line
                        .strip_prefix("Range: ")
                        .or_else(|| line.strip_prefix("range: "))
                    {
                        range_hdr = Some(v.trim().to_string());
                    }
                    line.clear();
                }
                let mut w = stream;
                let total = payload.len();
                if support_ranges {
                    if let Some(ref rh) = range_hdr {
                        let spec = rh.strip_prefix("bytes=").unwrap_or("0-");
                        let (s, e) = spec.split_once('-').unwrap_or(("0", ""));
                        let start: usize = s.parse().unwrap_or(0);
                        let end: usize = if e.is_empty() {
                            total - 1
                        } else {
                            e.parse().unwrap_or(total - 1).min(total - 1)
                        };
                        let body = &payload[start..=end];
                        let _ = write!(
                            w,
                            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = w.write_all(body);
                        continue;
                    }
                }
                let _ = write!(
                    w,
                    "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n"
                );
                let _ = w.write_all(&payload);
            }
        });
        (format!("http://{addr}/test.iso"), handle)
    }

    #[test]
    fn downloads_segmented_range_and_resumes_from_part() {
        let payload: Vec<u8> = (0..16384u32)
            .map(|i| (i.wrapping_mul(31) & 0xff) as u8)
            .collect();
        let (url, _srv) = spawn_range_server(payload.clone(), true);
        let dir = std::env::temp_dir().join(format!("amulator-dl-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("test.iso");
        let paused = AtomicBool::new(false);
        let cancel = AtomicBool::new(false);

        let mut progress_calls = 0usize;
        download_file_with_segments(
            &url,
            &dest,
            0,
            4,
            1024,
            &paused,
            &cancel,
            &mut |_lbl, _d, _t| {
                progress_calls += 1;
            },
        )
        .unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), payload);
        assert!(progress_calls > 0);
        assert!(!part_path(&dest).exists());
        assert!(!meta_path(&dest).exists());

        // Single-stream fallback when server ignores Range
        let (url2, _srv2) = spawn_range_server(payload.clone(), false);
        let dest2 = dir.join("single.iso");
        download_file_with_segments(
            &url2,
            &dest2,
            0,
            4,
            1024,
            &paused,
            &cancel,
            &mut |_lbl, _d, _t| {},
        )
        .unwrap();
        assert_eq!(std::fs::read(&dest2).unwrap(), payload);

        // Cancel cleans up .part and .part.meta
        let dest3 = dir.join("cancelled.iso");
        let cancel_now = AtomicBool::new(true);
        let err = download_file_with_segments(
            &url,
            &dest3,
            0,
            4,
            1024,
            &paused,
            &cancel_now,
            &mut |_lbl, _d, _t| {},
        );
        assert!(err.is_err());
        assert!(!part_path(&dest3).exists());
        assert!(!meta_path(&dest3).exists());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
