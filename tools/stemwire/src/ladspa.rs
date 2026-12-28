//! LADSPA 1.1 ABI (hand-written; matches `ladspa.h`) and the stereo plugin.

use std::ffi::{c_char, c_int, c_ulong, c_void, CStr};
use std::panic::{catch_unwind, AssertUnwindSafe};

use crate::engine::Engine;
use crate::shm::Shm;

pub const PORT_INPUT: c_int = 0x1;
pub const PORT_OUTPUT: c_int = 0x2;
pub const PORT_CONTROL: c_int = 0x4;
pub const PORT_AUDIO: c_int = 0x8;
pub const PROPERTY_HARD_RT_CAPABLE: c_int = 0x4;
pub const UNIQUE_ID: c_ulong = 0x5354_4501;
pub const LABEL: &CStr = c"stemwire";
pub const PORT_COUNT: usize = 4;

#[repr(C)]
pub struct LADSPA_PortRangeHint {
    pub hint_descriptor: c_int,
    pub lower_bound: f32,
    pub upper_bound: f32,
}

pub type Handle = *mut c_void;

#[repr(C)]
#[allow(non_camel_case_types)]
pub struct LADSPA_Descriptor {
    pub unique_id: c_ulong,
    pub label: *const c_char,
    pub properties: c_int,
    pub name: *const c_char,
    pub maker: *const c_char,
    pub copyright: *const c_char,
    pub port_count: c_ulong,
    pub port_descriptors: *const c_int,
    pub port_names: *const *const c_char,
    pub port_range_hints: *const LADSPA_PortRangeHint,
    pub implementation_data: *mut c_void,
    pub instantiate: Option<unsafe extern "C" fn(*const LADSPA_Descriptor, c_ulong) -> Handle>,
    pub connect_port: Option<unsafe extern "C" fn(Handle, c_ulong, *mut f32)>,
    pub activate: Option<unsafe extern "C" fn(Handle)>,
    pub run: Option<unsafe extern "C" fn(Handle, c_ulong)>,
    pub run_adding: Option<unsafe extern "C" fn(Handle, c_ulong)>,
    pub set_run_adding_gain: Option<unsafe extern "C" fn(Handle, f32)>,
    pub deactivate: Option<unsafe extern "C" fn(Handle)>,
    pub cleanup: Option<unsafe extern "C" fn(Handle)>,
}

// SAFETY: the descriptor and everything it points to is immutable static data.
unsafe impl Sync for LADSPA_Descriptor {}

#[repr(transparent)]
struct Names([*const c_char; PORT_COUNT]);
// SAFETY: pointers to string literals.
unsafe impl Sync for Names {}

static PORT_DESCRIPTORS: [c_int; PORT_COUNT] = [
    PORT_INPUT | PORT_AUDIO,
    PORT_INPUT | PORT_AUDIO,
    PORT_OUTPUT | PORT_AUDIO,
    PORT_OUTPUT | PORT_AUDIO,
];
static PORT_NAMES: Names = Names([
    c"In L".as_ptr(),
    c"In R".as_ptr(),
    c"Out L".as_ptr(),
    c"Out R".as_ptr(),
]);
const NO_HINT: LADSPA_PortRangeHint = LADSPA_PortRangeHint {
    hint_descriptor: 0,
    lower_bound: 0.0,
    upper_bound: 0.0,
};
static RANGE_HINTS: [LADSPA_PortRangeHint; PORT_COUNT] = [NO_HINT; PORT_COUNT];

static DESCRIPTOR: LADSPA_Descriptor = LADSPA_Descriptor {
    unique_id: UNIQUE_ID,
    label: LABEL.as_ptr(),
    properties: PROPERTY_HARD_RT_CAPABLE,
    name: c"stemwire 4-stem separator/mixer".as_ptr(),
    maker: c"stemwire".as_ptr(),
    copyright: c"MIT".as_ptr(),
    port_count: PORT_COUNT as c_ulong,
    port_descriptors: PORT_DESCRIPTORS.as_ptr(),
    port_names: PORT_NAMES.0.as_ptr(),
    port_range_hints: RANGE_HINTS.as_ptr(),
    implementation_data: std::ptr::null_mut(),
    instantiate: Some(instantiate),
    connect_port: Some(connect_port),
    activate: Some(activate),
    run: Some(run),
    run_adding: None,
    set_run_adding_gain: None,
    deactivate: None,
    cleanup: Some(cleanup),
};

#[no_mangle]
pub extern "C" fn ladspa_descriptor(index: c_ulong) -> *const LADSPA_Descriptor {
    if index == 0 {
        &DESCRIPTOR
    } else {
        std::ptr::null()
    }
}

struct Plugin {
    engine: Engine,
    shm: Option<Shm>,
    ports: [*mut f32; PORT_COUNT],
}

unsafe extern "C" fn instantiate(_: *const LADSPA_Descriptor, sample_rate: c_ulong) -> Handle {
    catch_unwind(|| {
        let sample_rate = u32::try_from(sample_rate).unwrap_or(48_000);
        // Without shared memory the plugin still runs, at unity gain.
        let shm = Shm::open_default()
            .map_err(|e| eprintln!("stemwire: shared memory unavailable: {e}"))
            .ok();
        let plugin = Plugin {
            engine: Engine::new(sample_rate),
            shm,
            ports: [std::ptr::null_mut(); PORT_COUNT],
        };
        Box::into_raw(Box::new(plugin)).cast::<c_void>()
    })
    .unwrap_or(std::ptr::null_mut())
}

unsafe extern "C" fn connect_port(handle: Handle, port: c_ulong, data: *mut f32) {
    // SAFETY: the host passes a handle returned by `instantiate`.
    let plugin = unsafe { &mut *handle.cast::<Plugin>() };
    if let Some(slot) = plugin.ports.get_mut(port as usize) {
        *slot = data;
    }
}

unsafe extern "C" fn activate(handle: Handle) {
    // SAFETY: as above.
    let plugin = unsafe { &mut *handle.cast::<Plugin>() };
    let _ = catch_unwind(AssertUnwindSafe(|| {
        plugin.engine.begin_block(plugin.shm.as_deref());
        plugin.engine.reset();
    }));
}

/// Real-time path: no allocation, no locks, no syscalls.
unsafe extern "C" fn run(handle: Handle, sample_count: c_ulong) {
    // SAFETY: as above.
    let plugin = unsafe { &mut *handle.cast::<Plugin>() };
    let [in_l, in_r, out_l, out_r] = plugin.ports;
    let n = sample_count as usize;
    let ok = catch_unwind(AssertUnwindSafe(|| {
        let controls = plugin.shm.as_deref();
        plugin.engine.begin_block(controls);
        for i in 0..n {
            // SAFETY: connected ports hold `sample_count` samples. Hosts may run
            // in place, so both inputs are read before either output is written.
            unsafe {
                let l = if in_l.is_null() {
                    0.0
                } else {
                    in_l.add(i).read()
                };
                let r = if in_r.is_null() {
                    l
                } else {
                    in_r.add(i).read()
                };
                let (l, r) = plugin.engine.process_sample(l, r);
                if !out_l.is_null() {
                    out_l.add(i).write(l);
                }
                if !out_r.is_null() {
                    out_r.add(i).write(r);
                }
            }
        }
        plugin.engine.end_block(controls);
    }));
    if ok.is_err() {
        for out in [out_l, out_r] {
            if !out.is_null() {
                // SAFETY: output ports hold `sample_count` samples.
                unsafe { out.write_bytes(0, n) };
            }
        }
    }
}

unsafe extern "C" fn cleanup(handle: Handle) {
    // SAFETY: called once, with the pointer from `Box::into_raw`.
    drop(unsafe { Box::from_raw(handle.cast::<Plugin>()) });
}
