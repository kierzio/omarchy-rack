//! Drives the plugin through its C ABI exactly as a host would, and proves that
//! `run()` performs no heap allocation.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::ffi::CStr;

use stemwire_ladspa::ladspa::*;
use stemwire_ladspa::shm::Shm;

struct Counting;

thread_local! {
    static ALLOCS: Cell<usize> = const { Cell::new(0) };
}

// SAFETY: delegates to the system allocator, only counting calls.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        ALLOCS.with(|c| c.set(c.get() + 1));
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        ALLOCS.with(|c| c.set(c.get() + 1));
        unsafe { System.dealloc(p, l) }
    }
}

#[global_allocator]
static A: Counting = Counting;

#[test]
#[allow(clippy::needless_range_loop)] // the index also drives the test clock
fn host_lifecycle_controls_and_allocation_free_run() {
    let path = std::env::temp_dir().join(format!("stemwire-abi-{}", std::process::id()));
    let _ = std::fs::remove_file(&path);
    // Only test in this binary, so no other thread reads the environment.
    std::env::set_var("STEMWIRE_SHM", &path);
    let shm = Shm::open(&path).unwrap();

    assert!(ladspa_descriptor(1).is_null());
    // SAFETY: the descriptor is static and the calls follow the LADSPA contract.
    unsafe {
        let d = &*ladspa_descriptor(0);
        assert_eq!(d.unique_id, 0x5354_4501);
        assert_eq!(CStr::from_ptr(d.label), c"stemwire");
        assert_eq!(d.port_count, 4);
        let kinds = std::slice::from_raw_parts(d.port_descriptors, 4);
        assert_eq!(kinds, [0x9, 0x9, 0xA, 0xA]);

        let h = (d.instantiate.unwrap())(d, 48_000);
        assert!(!h.is_null());
        const BLOCK: usize = 256;
        let mut io = [[0.0f32; BLOCK]; 2];
        let mut out = [[0.0f32; BLOCK]; 2];
        for (port, buf) in io.iter_mut().chain(out.iter_mut()).enumerate() {
            (d.connect_port.unwrap())(h, port as u64, buf.as_mut_ptr());
        }
        (d.activate.unwrap())(h);

        let signal = |i: usize| 0.4 * (i as f32 * 0.05).sin();
        let mut t = 0;
        let mut run_blocks = |count: usize, io: &mut [[f32; BLOCK]; 2], out: &[[f32; BLOCK]; 2]| {
            let (mut worst, mut loudest) = (0.0f32, 0.0f32);
            for _ in 0..count {
                for i in 0..BLOCK {
                    io[0][i] = signal(t + i);
                    io[1][i] = signal(t + i);
                }
                let before = ALLOCS.with(Cell::get);
                (d.run.unwrap())(h, BLOCK as u64);
                assert_eq!(ALLOCS.with(Cell::get), before, "run() touched the heap");
                for i in 0..BLOCK {
                    if t + i >= 2048 {
                        worst = worst.max((out[0][i] - signal(t + i - 2048)).abs());
                    }
                    loudest = loudest.max(out[0][i].abs());
                }
                t += BLOCK;
            }
            (worst, loudest)
        };

        let (error, _) = run_blocks(100, &mut io, &out);
        assert!(error < 1e-4, "flat mix is not unity: {error}");
        assert_eq!(shm.sample_rate(), 48_000);
        assert_eq!(shm.callbacks(), 100);
        assert!((0..4).map(|s| shm.rms(s)).sum::<f32>() > 0.05);

        (0..4).for_each(|s| shm.set_muted(s, true));
        run_blocks(40, &mut io, &out);
        let (_, loudest) = run_blocks(10, &mut io, &out);
        assert_eq!(loudest, 0.0, "muting every stem must silence the output");

        shm.set_bypass(true);
        run_blocks(40, &mut io, &out);
        let (error, _) = run_blocks(10, &mut io, &out);
        assert!(error < 1e-4, "bypass is not transparent: {error}");

        // In-place processing: inputs and outputs share buffers.
        (d.connect_port.unwrap())(h, 2, io[0].as_mut_ptr());
        (d.connect_port.unwrap())(h, 3, io[1].as_mut_ptr());
        (d.run.unwrap())(h, BLOCK as u64);
        assert!(io[0].iter().any(|v| v.abs() > 0.1));

        (d.cleanup.unwrap())(h);
    }
    std::fs::remove_file(path).unwrap();
}
