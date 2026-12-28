//! Proves the audio path performs no heap allocation, and drives the plugin
//! through its C ABI exactly as a LADSPA host does.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::ffi::CStr;

use sonar_room_ladspa::ladspa::{ladspa_descriptor, PORT_AUDIO, PORT_INPUT, PORT_OUTPUT};
use sonar_room_ladspa::shm::{Mix, Shm, SHM_ENV};
use sonar_room_ladspa::MAX_TAPS;

struct Counting;

thread_local! {
    static ARMED: Cell<bool> = const { Cell::new(false) };
    static HITS: Cell<usize> = const { Cell::new(0) };
}

fn note() {
    if ARMED.with(Cell::get) {
        HITS.with(|h| h.set(h.get() + 1));
    }
}

// SAFETY: forwards to the system allocator, only counting calls.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        note();
        System.alloc(layout)
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        note();
        System.dealloc(ptr, layout)
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        note();
        System.realloc(ptr, layout, new_size)
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

#[test]
fn plugin_runs_allocation_free_and_follows_shared_memory() {
    let path = std::env::temp_dir().join(format!("sonar-room-rt-{}", std::process::id()));
    let _ = std::fs::remove_file(&path);
    std::env::set_var(SHM_ENV, &path);
    let control = Shm::open(&path).unwrap();

    // SAFETY: the calls follow the LADSPA contract with valid buffers.
    unsafe {
        let d = &*ladspa_descriptor(0);
        assert!(ladspa_descriptor(1).is_null());
        assert_eq!(d.unique_id, 0x534E_5201);
        assert_eq!(d.port_count, 4);
        let ports = std::slice::from_raw_parts(d.port_descriptors, 4);
        assert_eq!(ports, [0x9, 0x9, 0xA, 0xA]);
        assert_eq!(PORT_INPUT | PORT_AUDIO, 0x9);
        assert_eq!(PORT_OUTPUT | PORT_AUDIO, 0xA);
        assert_eq!(
            CStr::from_ptr(d.label).to_str().unwrap(),
            "sonar_room_stereo"
        );

        let handle = d.instantiate.unwrap()(d, 48_000);
        assert!(!handle.is_null());
        // In-place processing: PipeWire may hand over the same buffer twice.
        let mut left = vec![0.0f32; 1024];
        let mut right = vec![0.0f32; 1024];
        for (port, buf) in [(0, &mut left), (1, &mut right)] {
            d.connect_port.unwrap()(handle, port, buf.as_mut_ptr());
        }
        d.connect_port.unwrap()(handle, 2, left.as_mut_ptr());
        d.connect_port.unwrap()(handle, 3, right.as_mut_ptr());
        d.activate.unwrap()(handle);

        let mut block = |value: f32| {
            left.fill(value);
            right.fill(value);
            ARMED.with(|a| a.set(true));
            d.run.unwrap()(handle, 1024);
            ARMED.with(|a| a.set(false));
            (left[1023], right[1023])
        };

        assert_eq!(block(0.5), (0.5, 0.5), "pass-through before any filter");

        // A 16384-tap gain-of-one-half filter, picked up while running.
        let mut h = vec![0.0f32; MAX_TAPS];
        h[0] = 0.5;
        control.publish("half", 48_000, &h, &h).unwrap();
        for _ in 0..40 {
            block(0.5);
        }
        assert!((block(0.5).0 - 0.25).abs() < 1e-5);

        control
            .set_mix(Mix {
                wet: 1.0,
                dry: 0.0,
                bypass: true,
            })
            .unwrap();
        for _ in 0..10 {
            block(0.5);
        }
        assert!((block(0.5).1 - 0.5).abs() < 1e-4, "bypass restores input");

        // A filter for the wrong sample rate must not be applied.
        control
            .set_mix(Mix {
                wet: 1.0,
                dry: 0.0,
                bypass: false,
            })
            .unwrap();
        control.publish("wrong", 44_100, &h, &h).unwrap();
        for _ in 0..40 {
            block(0.5);
        }
        assert!((block(0.5).0 - 0.5).abs() < 1e-5);

        d.cleanup.unwrap()(handle);
    }
    assert_eq!(HITS.with(Cell::get), 0, "heap used on the audio path");
    let _ = std::fs::remove_file(&path);
}
