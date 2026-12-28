//! LADSPA plugin: stereo in, stereo out, controlled entirely through shared
//! memory. The ABI declarations mirror `ladspa.h` version 1.1.

use std::ffi::{c_char, c_int, c_ulong, c_void};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;
use std::ptr;

use crate::convolver::StereoConvolver;
use crate::shm::{self, Shm};
use crate::MAX_TAPS;

pub const UNIQUE_ID: c_ulong = 0x534E_5201;
pub const LABEL: &str = "sonar_room_stereo";

pub const PORT_INPUT: c_int = 0x1;
pub const PORT_OUTPUT: c_int = 0x2;
pub const PORT_AUDIO: c_int = 0x8;
const PROPERTY_HARD_RT_CAPABLE: c_int = 0x4;
const PORT_COUNT: usize = 4;
/// Gain smoothing time for wet/dry/bypass changes.
const SMOOTHING_SECONDS: f32 = 0.01;

#[repr(C)]
pub struct PortRangeHint {
    pub hint: c_int,
    pub lower: f32,
    pub upper: f32,
}

#[repr(C)]
pub struct Descriptor {
    pub unique_id: c_ulong,
    pub label: *const c_char,
    pub properties: c_int,
    pub name: *const c_char,
    pub maker: *const c_char,
    pub copyright: *const c_char,
    pub port_count: c_ulong,
    pub port_descriptors: *const c_int,
    pub port_names: *const *const c_char,
    pub port_range_hints: *const PortRangeHint,
    pub implementation_data: *mut c_void,
    pub instantiate: Option<unsafe extern "C" fn(*const Descriptor, c_ulong) -> *mut c_void>,
    pub connect_port: Option<unsafe extern "C" fn(*mut c_void, c_ulong, *mut f32)>,
    pub activate: Option<unsafe extern "C" fn(*mut c_void)>,
    pub run: Option<unsafe extern "C" fn(*mut c_void, c_ulong)>,
    pub run_adding: Option<unsafe extern "C" fn(*mut c_void, c_ulong)>,
    pub set_run_adding_gain: Option<unsafe extern "C" fn(*mut c_void, f32)>,
    pub deactivate: Option<unsafe extern "C" fn(*mut c_void)>,
    pub cleanup: Option<unsafe extern "C" fn(*mut c_void)>,
}

/// Processing state of one plugin instance, independent of the C ABI.
pub struct Processor {
    convolver: StereoConvolver,
    shm: Option<Shm>,
    sample_rate: u32,
    seen_generation: u64,
    wet: f32,
    dry: f32,
    smoothing: f32,
}

impl Processor {
    /// Not real-time safe. A missing or unusable segment leaves audio untouched.
    pub fn new(sample_rate: u32, shm_path: &Path) -> Self {
        let mut p = Self {
            convolver: StereoConvolver::new(MAX_TAPS),
            shm: Shm::open(shm_path).ok(),
            sample_rate,
            seen_generation: 0,
            wet: 1.0,
            dry: 0.0,
            smoothing: 1.0 - (-1.0 / (SMOOTHING_SECONDS * sample_rate.max(1) as f32)).exp(),
        };
        if let Some(shm) = &p.shm {
            (p.wet, p.dry) = target_gains(shm);
            let (l, r) = p.convolver.staging();
            if let Some(info) = shm.read_filter(l, r) {
                p.seen_generation = info.generation;
                if info.sample_rate == sample_rate {
                    p.convolver.begin_swap(info.taps);
                    // Completes the pending load at once; nothing is playing yet.
                    p.convolver.reset();
                }
            }
        }
        p
    }

    pub fn reset(&mut self) {
        self.convolver.reset();
    }

    /// Pick up a newly published filter if there is one. Real-time safe.
    fn poll(&mut self) {
        let Some(shm) = &self.shm else { return };
        if !self.convolver.is_idle() || shm.generation() == self.seen_generation {
            return;
        }
        let (l, r) = self.convolver.staging();
        if let Some(info) = shm.read_filter(l, r) {
            self.seen_generation = info.generation;
            let taps = if info.sample_rate == self.sample_rate {
                info.taps
            } else {
                // A filter designed for another rate would be wrong: pass through.
                l[0] = 1.0;
                r[0] = 1.0;
                1
            };
            self.convolver.begin_swap(taps);
        }
    }

    /// Process `n` frames. Input and output buffers may alias.
    ///
    /// # Safety
    /// Every non-null pointer must be valid for `n` samples.
    pub unsafe fn run(&mut self, inputs: [*const f32; 2], outputs: [*mut f32; 2], n: usize) {
        self.poll();
        let (wet, dry) = match &self.shm {
            Some(shm) => target_gains(shm),
            None => (1.0, 0.0),
        };
        for i in 0..n {
            let [l, r] = inputs.map(|p| if p.is_null() { 0.0 } else { *p.add(i) });
            let (fl, fr) = self.convolver.process_frame(l, r);
            self.wet = approach(self.wet, wet, self.smoothing);
            self.dry = approach(self.dry, dry, self.smoothing);
            let out = [self.wet * fl + self.dry * l, self.wet * fr + self.dry * r];
            for (p, v) in outputs.into_iter().zip(out) {
                if !p.is_null() {
                    *p.add(i) = v;
                }
            }
        }
    }
}

fn target_gains(shm: &Shm) -> (f32, f32) {
    let mix = shm.mix();
    if mix.bypass {
        (0.0, 1.0)
    } else {
        (mix.wet, mix.dry)
    }
}

#[inline]
fn approach(current: f32, target: f32, k: f32) -> f32 {
    if (target - current).abs() < 1e-5 {
        target
    } else {
        current + k * (target - current)
    }
}

struct Instance {
    processor: Processor,
    ports: [*mut f32; PORT_COUNT],
}

unsafe extern "C" fn instantiate(_: *const Descriptor, sample_rate: c_ulong) -> *mut c_void {
    catch_unwind(|| {
        let instance = Box::new(Instance {
            processor: Processor::new(sample_rate as u32, &shm::default_path()),
            ports: [ptr::null_mut(); PORT_COUNT],
        });
        Box::into_raw(instance).cast::<c_void>()
    })
    .unwrap_or(ptr::null_mut())
}

unsafe extern "C" fn connect_port(handle: *mut c_void, port: c_ulong, data: *mut f32) {
    if let Some(instance) = handle.cast::<Instance>().as_mut() {
        if let Some(slot) = instance.ports.get_mut(port as usize) {
            *slot = data;
        }
    }
}

unsafe extern "C" fn activate(handle: *mut c_void) {
    if let Some(instance) = handle.cast::<Instance>().as_mut() {
        let _ = catch_unwind(AssertUnwindSafe(|| instance.processor.reset()));
    }
}

unsafe extern "C" fn run(handle: *mut c_void, sample_count: c_ulong) {
    let Some(instance) = handle.cast::<Instance>().as_mut() else {
        return;
    };
    let [in_l, in_r, out_l, out_r] = instance.ports;
    let n = sample_count as usize;
    let result = catch_unwind(AssertUnwindSafe(|| {
        instance.processor.run([in_l, in_r], [out_l, out_r], n);
    }));
    if result.is_err() {
        for p in [out_l, out_r] {
            if !p.is_null() {
                ptr::write_bytes(p, 0, n);
            }
        }
    }
}

unsafe extern "C" fn cleanup(handle: *mut c_void) {
    if !handle.is_null() {
        drop(Box::from_raw(handle.cast::<Instance>()));
    }
}

#[repr(transparent)]
struct Strings([*const c_char; PORT_COUNT]);
// SAFETY: immutable pointers to 'static data.
unsafe impl Sync for Strings {}
// SAFETY: every pointer refers to 'static data and nothing is ever mutated.
unsafe impl Sync for Descriptor {}

static PORT_DESCRIPTORS: [c_int; PORT_COUNT] = [
    PORT_INPUT | PORT_AUDIO,
    PORT_INPUT | PORT_AUDIO,
    PORT_OUTPUT | PORT_AUDIO,
    PORT_OUTPUT | PORT_AUDIO,
];

static PORT_NAMES: Strings = Strings([
    c"In L".as_ptr(),
    c"In R".as_ptr(),
    c"Out L".as_ptr(),
    c"Out R".as_ptr(),
]);

const NO_HINT: PortRangeHint = PortRangeHint {
    hint: 0,
    lower: 0.0,
    upper: 0.0,
};
static PORT_HINTS: [PortRangeHint; PORT_COUNT] = [NO_HINT; PORT_COUNT];

static DESCRIPTOR: Descriptor = Descriptor {
    unique_id: UNIQUE_ID,
    label: c"sonar_room_stereo".as_ptr(),
    properties: PROPERTY_HARD_RT_CAPABLE,
    name: c"Sonar Room Correction (Stereo Convolver)".as_ptr(),
    maker: c"sonar-room".as_ptr(),
    copyright: c"MIT".as_ptr(),
    port_count: PORT_COUNT as c_ulong,
    port_descriptors: PORT_DESCRIPTORS.as_ptr(),
    port_names: PORT_NAMES.0.as_ptr(),
    port_range_hints: PORT_HINTS.as_ptr(),
    implementation_data: ptr::null_mut(),
    instantiate: Some(instantiate),
    connect_port: Some(connect_port),
    activate: Some(activate),
    run: Some(run),
    run_adding: None,
    set_run_adding_gain: None,
    deactivate: None,
    cleanup: Some(cleanup),
};

/// LADSPA entry point.
#[no_mangle]
pub extern "C" fn ladspa_descriptor(index: c_ulong) -> *const Descriptor {
    if index == 0 {
        &DESCRIPTOR
    } else {
        ptr::null()
    }
}
