//! Exercise the CoreMIDI boundary without a physical keyboard or speaker output.
#![cfg(target_os = "macos")]

use midir::{MidiOutput, os::unix::VirtualOutput};
use msk_core::part::ensure_keyboard;
use msk_midi::{HardwareMidiInput, MonotonicClock, list_input_ports};
use std::time::{Duration, Instant};

#[test]
#[ignore = "creates two temporary virtual CoreMIDI sources"]
fn same_name_keyboards_keep_their_own_events_after_reordering()
-> Result<(), Box<dyn std::error::Error>> {
    let name = format!("msk-keyboard-{}", std::process::id());
    let mut sources = Vec::new();
    for _ in 0..2 {
        sources.push(MidiOutput::new(&name)?.create_virtual(&name)?);
    }
    let start = Instant::now();
    let ports = loop {
        let ports: Vec<_> = list_input_ports()?
            .into_iter()
            .filter(|p| p.name.contains(&name))
            .collect();
        if ports.len() == 2 {
            break ports;
        }
        if start.elapsed() > Duration::from_secs(3) {
            return Err(format!("Expected two CoreMIDI sources, got {ports:?}").into());
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_ne!(ports[0].id, ports[1].id);
    let clock = MonotonicClock::new();
    let mut inputs = Vec::new();
    let mut parts = Vec::new();
    for (i, port) in ports.iter().enumerate() {
        let mut stale = port.clone();
        stale.index = ports[1 - i].index;
        let (mut tx, rx) = rtrb::RingBuffer::new(16);
        let input = HardwareMidiInput::connect_endpoint(&stale, i as u16, clock, move |event| {
            let _ = tx.push(event);
        })?;
        assert_eq!(input.endpoint_id(), port.id);
        ensure_keyboard(&mut parts, input.endpoint_id(), input.port_name());
        inputs.push((input, rx));
    }
    assert_eq!(parts.len(), 2);
    let mut missing = ports[0].clone();
    missing.id = format!("{name}-missing");
    assert!(HardwareMidiInput::connect_endpoint(&missing, 3, clock, |_| {}).is_err());

    for (i, source) in sources.iter_mut().enumerate() {
        source.send(&[0x90, 60, 90 + i as u8])?;
    }
    sources[0].send(&[0xb0, 64, 127])?;
    sources[0].send(&[0x80, 60, 0])?;
    sources[1].send(&[0x80, 60, 1])?;
    let start = Instant::now();
    while inputs.iter().map(|(_, rx)| rx.slots()).sum::<usize>() < 5 {
        if start.elapsed() > Duration::from_secs(3) {
            return Err("CoreMIDI delivery timeout".into());
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    // Enumeration order is independent of source creation order.
    let mut streams = Vec::new();
    for (input, mut rx) in inputs {
        let mut events = Vec::new();
        while let Ok(event) = rx.pop() {
            assert_eq!(event.port_id, input.port_id());
            events.push(event.bytes);
        }
        streams.push(events);
    }
    streams.sort();
    assert_eq!(streams[0], [[0x90, 60, 90], [0xb0, 64, 127], [0x80, 60, 0]]);
    assert_eq!(streams[1], [[0x90, 60, 91], [0x80, 60, 1]]);
    Ok(())
}
