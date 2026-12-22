//! NVIDIA GPU usage through the driver's own library (NVML), loaded at run
//! time so whyslow neither needs nor links against it. Other vendors report
//! usage in sysfs, which `sample` reads directly.

use std::ffi::{c_char, c_int, c_uint, c_void};
use std::fs;
use std::path::Path;

use crate::sample::{Temp, TempKind};

type Device = *mut c_void;

#[repr(C)]
#[derive(Default)]
struct Utilization {
    gpu: c_uint,
    memory: c_uint,
}

struct Nvml {
    count: unsafe extern "C" fn(*mut c_uint) -> c_int,
    handle: unsafe extern "C" fn(c_uint, *mut Device) -> c_int,
    utilization: unsafe extern "C" fn(Device, *mut Utilization) -> c_int,
    temperature: unsafe extern "C" fn(Device, c_int, *mut c_uint) -> c_int,
}

pub struct Gpu {
    present: bool,
    nvml: Option<Nvml>,
    tried: bool,
}

impl Gpu {
    pub fn new() -> Self {
        Self { present: Path::new("/proc/driver/nvidia").exists(), nvml: None, tried: false }
    }

    /// Busiest NVIDIA GPU in percent; also appends its temperature.
    pub fn sample(&mut self, temps: &mut Vec<Temp>) -> Option<f64> {
        // Asking a sleeping laptop GPU for its usage would wake it and drain the battery.
        if !self.present || !nvidia_awake() {
            return None;
        }
        if !self.tried {
            self.tried = true;
            self.nvml = Nvml::load();
        }
        let n = self.nvml.as_ref()?;
        let mut busiest: Option<f64> = None;
        let mut count = 0;
        // SAFETY: the pointers come from NVML's documented C API and every
        // out-parameter is a valid local. Handles are used only on success (0).
        unsafe {
            if (n.count)(&mut count) != 0 {
                return None;
            }
            for i in 0..count {
                let mut dev: Device = std::ptr::null_mut();
                if (n.handle)(i, &mut dev) != 0 {
                    continue;
                }
                let mut u = Utilization::default();
                if (n.utilization)(dev, &mut u) == 0 {
                    busiest = Some(busiest.unwrap_or(0.0).max(f64::from(u.gpu)));
                }
                let mut t = 0;
                if (n.temperature)(dev, 0, &mut t) == 0 {
                    temps.push(Temp { label: "GPU".into(), kind: TempKind::Gpu, celsius: f64::from(t), crit: None });
                }
            }
        }
        busiest
    }
}

impl Nvml {
    fn load() -> Option<Self> {
        // SAFETY: the names are NUL-terminated and each symbol is cast to the
        // signature given in nvml.h. The library stays loaded until exit.
        unsafe {
            let lib = libc::dlopen(c"libnvidia-ml.so.1".as_ptr(), libc::RTLD_NOW);
            if lib.is_null() {
                return None;
            }
            let sym = |name: *const c_char| {
                let p = libc::dlsym(lib, name);
                (!p.is_null()).then_some(p)
            };
            let init = std::mem::transmute::<*mut c_void, unsafe extern "C" fn() -> c_int>(sym(c"nvmlInit_v2".as_ptr())?);
            let nvml = Nvml {
                count: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*mut c_uint) -> c_int>(sym(c"nvmlDeviceGetCount_v2".as_ptr())?),
                handle: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(c_uint, *mut Device) -> c_int>(sym(c"nvmlDeviceGetHandleByIndex_v2".as_ptr())?),
                utilization: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(Device, *mut Utilization) -> c_int>(sym(c"nvmlDeviceGetUtilizationRates".as_ptr())?),
                temperature: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(Device, c_int, *mut c_uint) -> c_int>(sym(c"nvmlDeviceGetTemperature".as_ptr())?),
            };
            (init() == 0).then_some(nvml)
        }
    }
}

fn nvidia_awake() -> bool {
    let Ok(dir) = fs::read_dir("/sys/bus/pci/drivers/nvidia") else { return false };
    dir.flatten().any(|e| fs::read_to_string(e.path().join("power/runtime_status")).is_ok_and(|s| s.trim() != "suspended"))
}
