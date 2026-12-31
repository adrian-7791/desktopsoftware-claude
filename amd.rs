// SPDX-License-Identifier: Apache-2.0

//! AMD GPU telemetry through ADL (`atiadlxx.dll`, part of the driver).

use std::ffi::{CStr, c_void};

use core_model::{GpuSnapshot, Metric};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExA,
};
use windows::core::{PCSTR, s};

use super::GpuProvider;

type Context = *mut c_void;
type Alloc = unsafe extern "system" fn(i32) -> *mut c_void;
type Create = unsafe extern "C" fn(Alloc, i32, *mut Context) -> i32;
type Count = unsafe extern "C" fn(Context, *mut i32) -> i32;
type Query = unsafe extern "C" fn(Context, i32, *mut PmLog) -> i32;
type Used = unsafe extern "C" fn(Context, i32, *mut i32) -> i32;
type Memory = unsafe extern "C" fn(Context, i32, *mut MemoryInfo) -> i32;

#[repr(C)]
#[derive(Clone, Copy)]
struct Sensor {
    supported: i32,
    value: i32,
}

#[repr(C)]
struct PmLog {
    size: i32,
    sensors: [Sensor; 256],
}

#[repr(C)]
struct MemoryInfo {
    size: i64,
    kind: [u8; 256],
    bandwidth: i64,
}

// Indices of ADL_PMLOG_SENSORS.
const GFX_CLOCK: usize = 1;
const MEMORY_CLOCK: usize = 2;
const EDGE_TEMPERATURE: usize = 8;
const FAN_RPM: usize = 14;
const FAN_PERCENT: usize = 15;
const GFX_ACTIVITY: usize = 19;
const ASIC_POWER: usize = 23;

/// Only used by ADL for lists it returns; none of those are asked for.
unsafe extern "system" fn alloc(size: i32) -> *mut c_void {
    Box::leak(vec![0u64; (size.max(0) as usize).div_ceil(8)].into_boxed_slice())
        .as_mut_ptr()
        .cast()
}

pub struct AmdGpuProvider {
    context: Context,
    adapter: i32,
    query: Query,
    used: Option<Used>,
    total_mb: Option<u64>,
}

// SAFETY: the context is only used through `&mut self`.
unsafe impl Send for AmdGpuProvider {}

impl AmdGpuProvider {
    /// Returns a provider for the first AMD card with a fan, so that the
    /// graphics of the processor are not taken for the card.
    pub fn init() -> Option<Self> {
        // SAFETY: the signatures and layouts follow the ADL SDK.
        unsafe {
            let library =
                LoadLibraryExA(s!("atiadlxx.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
            let find = |name: &CStr| GetProcAddress(library, PCSTR(name.as_ptr().cast()));
            macro_rules! load {
                ($name:literal, $kind:ty) => {
                    std::mem::transmute::<_, $kind>(find($name)?)
                };
            }
            let create = load!(c"ADL2_Main_Control_Create", Create);
            let count = load!(c"ADL2_Adapter_NumberOfAdapters_Get", Count);
            let query = load!(c"ADL2_New_QueryPMLogData_Get", Query);

            let mut context: Context = std::ptr::null_mut();
            let mut adapters = 0;
            if create(alloc, 1, &mut context) != 0 || count(context, &mut adapters) != 0 {
                return None;
            }
            let adapter = (0..adapters).find(|&index| {
                let mut log: PmLog = std::mem::zeroed();
                query(context, index, &mut log) == 0
                    && (log.sensors[FAN_RPM].supported != 0
                        || log.sensors[FAN_PERCENT].supported != 0)
            })?;
            let used = find(c"ADL2_Adapter_VRAMUsage_Get")
                .map(|f| std::mem::transmute::<_, Used>(f));
            let total_mb = find(c"ADL2_Adapter_MemoryInfo_Get").and_then(|f| {
                let info_of = std::mem::transmute::<_, Memory>(f);
                let mut info: MemoryInfo = std::mem::zeroed();
                (info_of(context, adapter, &mut info) == 0).then(|| info.size as u64 / (1024 * 1024))
            });
            Some(Self {
                context,
                adapter,
                query,
                used,
                total_mb,
            })
        }
    }
}

impl GpuProvider for AmdGpuProvider {
    fn sample(&mut self) -> GpuSnapshot {
        // SAFETY: context and adapter were checked in `init`.
        let (log, used) = unsafe {
            let mut log: PmLog = std::mem::zeroed();
            if (self.query)(self.context, self.adapter, &mut log) != 0 {
                log = std::mem::zeroed();
            }
            let used = self.used.and_then(|f| {
                let mut mb = 0;
                (f(self.context, self.adapter, &mut mb) == 0).then_some(mb as u64)
            });
            (log, used)
        };
        let read = |index: usize| {
            let sensor = log.sensors[index];
            (sensor.supported != 0).then_some(sensor.value)
        };
        fn metric<T>(value: Option<T>) -> Metric<T> {
            value.map_or_else(
                || Metric::unavailable("ADL reading unavailable"),
                Metric::available,
            )
        }
        GpuSnapshot {
            name: "AMD Radeon".to_owned(),
            usage_percent: metric(read(GFX_ACTIVITY).map(|v| v as f32)),
            temperature_c: metric(read(EDGE_TEMPERATURE).map(|v| v as f32)),
            power_watts: metric(read(ASIC_POWER).map(|v| v as f32)),
            memory_used_mb: metric(used),
            memory_total_mb: metric(self.total_mb),
            core_clock_mhz: metric(read(GFX_CLOCK).map(|v| v as u32)),
            memory_clock_mhz: metric(read(MEMORY_CLOCK).map(|v| v as u32)),
            fan_percent: metric(read(FAN_PERCENT).map(|v| v as u32)),
        }
    }
}
