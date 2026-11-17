//! Host analogue of the firmware `SENSOR_CHANNEL` hand-off.
//!
//! The board uses `embassy_sync::channel::Channel<EspRawMutex, String, 4>`
//! between the microphone core and the network task. This test uses the same
//! channel API with the host-safe critical-section mutex and checks that a
//! `VOICE_EVENT` payload crosses threads promptly without loss.

use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::Channel;

static CHANNEL: Channel<CriticalSectionRawMutex, String, 4> = Channel::new();

#[test]
fn voice_event_cross_thread_channel_delivers_promptly() {
    let (done_tx, done_rx) = mpsc::channel();
    let started = Instant::now();

    let producer = thread::spawn(|| {
        for index in 0..100 {
            let payload = format!(
                "VOICE_EVENT:{{\"event\":\"command\",\"query\":\"test {index}\",\"confidence\":0.9}}"
            );
            loop {
                if CHANNEL.try_send(payload.clone()).is_ok() {
                    break;
                }
                thread::yield_now();
            }
        }
    });

    let consumer = thread::spawn(move || {
        let mut latencies = Vec::with_capacity(100);
        for index in 0..100 {
            let sent = Instant::now();
            let payload = loop {
                if let Ok(payload) = CHANNEL.try_receive() {
                    break payload;
                }
                thread::yield_now();
            };
            latencies.push(sent.elapsed());
            assert!(payload.starts_with("VOICE_EVENT:"));
            assert!(payload.contains(&format!("test {index}")));
        }
        done_tx.send(latencies).unwrap();
    });

    producer.join().unwrap();
    consumer.join().unwrap();
    let latencies = done_rx.recv().unwrap();
    let elapsed = started.elapsed();
    let worst = latencies.iter().max().copied().unwrap_or_default();

    assert_eq!(latencies.len(), 100);
    assert!(
        worst < Duration::from_millis(500),
        "VOICE_EVENT delivery stalled for {worst:?}"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "channel throughput too low: {elapsed:?}"
    );
}
