use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use ratune_player::{spawn_player, PlayerCommand, PlayerEvent};

fn write_silence_wav(path: &Path, duration: Duration) {
    let sample_rate = 44_100u32;
    let channels = 2u16;
    let bits_per_sample = 16u16;
    let frames = (sample_rate as u64 * duration.as_millis() as u64 / 1000) as u32;
    let data_bytes = frames * u32::from(channels) * u32::from(bits_per_sample) / 8;
    let byte_rate = sample_rate * u32::from(channels) * u32::from(bits_per_sample) / 8;
    let block_align = channels * bits_per_sample / 8;

    let mut f = File::create(path).expect("create wav");
    f.write_all(b"RIFF").unwrap();
    f.write_all(&(36 + data_bytes).to_le_bytes()).unwrap();
    f.write_all(b"WAVE").unwrap();
    f.write_all(b"fmt ").unwrap();
    f.write_all(&16u32.to_le_bytes()).unwrap();
    f.write_all(&1u16.to_le_bytes()).unwrap();
    f.write_all(&channels.to_le_bytes()).unwrap();
    f.write_all(&sample_rate.to_le_bytes()).unwrap();
    f.write_all(&byte_rate.to_le_bytes()).unwrap();
    f.write_all(&block_align.to_le_bytes()).unwrap();
    f.write_all(&bits_per_sample.to_le_bytes()).unwrap();
    f.write_all(b"data").unwrap();
    f.write_all(&data_bytes.to_le_bytes()).unwrap();
    f.write_all(&vec![0u8; data_bytes as usize]).unwrap();
}

fn temp_wav(name: &str, duration: Duration) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "ratune-stop-{}-{}-{name}.wav",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    write_silence_wav(&path, duration);
    path
}

fn wait_for(
    rx: &Receiver<PlayerEvent>,
    timeout: Duration,
    mut pred: impl FnMut(&PlayerEvent) -> bool,
) -> Vec<String> {
    let deadline = Instant::now() + timeout;
    let mut seen = Vec::new();
    while Instant::now() < deadline {
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(ev) => {
                let matched = pred(&ev);
                seen.push(format!("{ev:?}"));
                if matched {
                    return seen;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(_) => break,
        }
    }
    seen
}

fn drain_for(rx: &Receiver<PlayerEvent>, wait: Duration) -> Vec<PlayerEvent> {
    let deadline = Instant::now() + wait;
    let mut out = Vec::new();
    while Instant::now() < deadline {
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(ev) => out.push(ev),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(_) => break,
        }
    }
    out
}

fn shutdown(
    tx: std::sync::mpsc::Sender<PlayerCommand>,
    handle: std::thread::JoinHandle<()>,
    path: &Path,
) {
    let _ = tx.send(PlayerCommand::Quit);
    let _ = handle.join();
    let _ = std::fs::remove_file(path);
}

#[test]
fn stop_does_not_emit_track_ended() {
    let path = temp_wav("halt", Duration::from_secs(4));
    let (tx, rx, handle, _) = spawn_player();
    tx.send(PlayerCommand::PlayCached {
        path: path.clone(),
        duration: Some(Duration::from_secs(4)),
        gen: 1,
        replay_gain: None,
    })
    .unwrap();

    let started = wait_for(&rx, Duration::from_secs(5), |ev| {
        matches!(ev, PlayerEvent::TrackStarted)
    });
    assert!(
        started.iter().any(|e| e.contains("TrackStarted")),
        "track never started: {started:?}"
    );

    // Let a couple of engine ticks run so Stop lands while the sink is active.
    let _ = drain_for(&rx, Duration::from_millis(1200));
    tx.send(PlayerCommand::Stop).unwrap();
    let after = drain_for(&rx, Duration::from_secs(2));
    shutdown(tx, handle, &path);

    assert!(
        !after
            .iter()
            .any(|ev| matches!(ev, PlayerEvent::TrackEnded | PlayerEvent::TrackAdvanced)),
        "Stop must not look like a natural end or skip: {after:?}"
    );
}

#[test]
fn play_after_stop_starts_a_new_track() {
    let path = temp_wav("replay", Duration::from_secs(4));
    let (tx, rx, handle, _) = spawn_player();
    tx.send(PlayerCommand::PlayCached {
        path: path.clone(),
        duration: Some(Duration::from_secs(4)),
        gen: 1,
        replay_gain: None,
    })
    .unwrap();
    let started = wait_for(&rx, Duration::from_secs(5), |ev| {
        matches!(ev, PlayerEvent::TrackStarted)
    });
    assert!(
        started.iter().any(|e| e.contains("TrackStarted")),
        "track never started: {started:?}"
    );

    tx.send(PlayerCommand::Stop).unwrap();
    let _ = drain_for(&rx, Duration::from_millis(800));
    tx.send(PlayerCommand::PlayCached {
        path: path.clone(),
        duration: Some(Duration::from_secs(4)),
        gen: 2,
        replay_gain: None,
    })
    .unwrap();
    let restarted = wait_for(&rx, Duration::from_secs(5), |ev| {
        matches!(ev, PlayerEvent::TrackStarted)
    });
    shutdown(tx, handle, &path);
    assert!(
        restarted.iter().any(|e| e.contains("TrackStarted")),
        "Play after Stop never started: {restarted:?}"
    );
}

#[test]
fn natural_end_still_emits_track_ended() {
    let path = temp_wav("end", Duration::from_millis(1200));
    let (tx, rx, handle, _) = spawn_player();
    tx.send(PlayerCommand::PlayCached {
        path: path.clone(),
        duration: Some(Duration::from_millis(1200)),
        gen: 1,
        replay_gain: None,
    })
    .unwrap();

    let started = wait_for(&rx, Duration::from_secs(5), |ev| {
        matches!(ev, PlayerEvent::TrackStarted)
    });
    assert!(
        started.iter().any(|e| e.contains("TrackStarted")),
        "track never started: {started:?}"
    );

    let progressed = wait_for(&rx, Duration::from_secs(2), |ev| {
        matches!(ev, PlayerEvent::Progress { .. })
    });
    if !progressed.iter().any(|e| e.contains("Progress")) {
        shutdown(tx, handle, &path);
        eprintln!("skipping natural-end check: player produced no Progress (no audio output?)");
        return;
    }

    let ended = wait_for(&rx, Duration::from_secs(4), |ev| {
        matches!(ev, PlayerEvent::TrackEnded)
    });
    shutdown(tx, handle, &path);
    assert!(
        ended.iter().any(|e| e.contains("TrackEnded")),
        "natural end should still emit TrackEnded: {ended:?}"
    );
}
