//! Sherex AMD: AMD Anti-Lag 2, the latency reduction of AMD's driver, as the
//! Anti-Lag 2 SDK gives it to a game (`ffx_antilag2_dx12.h`, MIT, AMD
//! GPUOpen `AntiLag2-SDK`). Where Anti-Lag 1 (the Adrenalin switch alone)
//! delays the frame inside the driver, Anti-Lag 2 holds the game's own
//! thread just before it reads the pads, mouse and keyboard, so the input a
//! frame shows is read as late as it can be.
//!
//! The driver's interface is `IAmdExtAntiLagApi`, made from the host device
//! by `amdxc64.dll`'s `AmdExtD3DCreateInterface` (the driver's own DLL, in
//! the process once an AMD card's D3D12 device is). Its one method,
//! `UpdateAntiLagState`, sets the mode given an `APIData_v1` and, given
//! nothing, makes the latency-reducing wait. The wait stands where
//! [`crate::reflex`]'s sleep does: at the start of the title's in-game tick,
//! on its update thread, before the job graph that reads the input
//! ([`tick_begin`]).
//!
//! With frame generation (FSR or XeSS through the layer's presenter) the SDK
//! also needs each present marked as generated or not; the layer paces those
//! pictures itself, so Anti-Lag 2 stands aside while a generator runs.
//!
//! `LARP_ANTILAG=0` keeps it off; on is the default on an AMD card.
//!
//! Pinga 1.4.6: the settings menu's `anti_lag` (in the place of NVIDIA
//! Reflex) turns it on or off while the title runs ([`ask`]); without a
//! choice there, the launcher's `LARP_ANTILAG` stands.

use std::ffi::c_void;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering::Relaxed};
use std::time::Instant;

use windows::core::{GUID, Interface};

/// `IAmdExtAntiLagApi`.
const IID_ANTILAG: GUID = GUID::from_u128(0x44085fbe_e839_40c5_bf38_0ebc5ab4d0a6);

/// `APIData_v1`.
#[repr(C)]
struct ApiData {
    size: u32,
    version: u32,
    /// 1 on, 2 off.
    mode: u32,
    control: *const u8,
    control_len: u32,
    /// A frame rate limit, 0 for none.
    max_fps: u32,
}

const _: () = assert!(size_of::<ApiData>() == 32);

const MODE_ON: u32 = 1;
const MODE_OFF: u32 = 2;

type Update = unsafe extern "system" fn(this: *mut c_void, data: *mut c_void) -> i32;
type CreateInterface = unsafe extern "C" fn(outer: *mut c_void, iid: *const GUID, out: *mut *mut c_void) -> i32;

/// The driver's interface (it lives as long as the process).
struct Api {
    this: usize,
    update: Update,
}

impl Api {
    fn call(&self, data: Option<&mut ApiData>) -> i32 {
        let data = data.map_or(std::ptr::null_mut(), |d| std::ptr::from_mut(d).cast());
        // SAFETY: the driver's interface and a structure of the version it names, or nothing.
        unsafe { (self.update)(self.this as *mut c_void, data) }
    }

    fn set(&self, on: bool) -> i32 {
        let mut data = ApiData {
            size: size_of::<ApiData>() as u32,
            version: 1,
            mode: if on { MODE_ON } else { MODE_OFF },
            control: std::ptr::null(),
            control_len: 0,
            max_fps: 0,
        };
        self.call(Some(&mut data))
    }
}

/// Whether Anti-Lag 2 is asked for (`LARP_ANTILAG`, on unless `0`/`off`).
fn asked() -> bool {
    static ASKED: OnceLock<bool> = OnceLock::new();
    *ASKED.get_or_init(|| {
        !std::env::var("LARP_ANTILAG")
            .ok()
            .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false"))
    })
}

/// Pinga 1.4.6: the settings menu's choice: 0 none (the launcher's
/// `LARP_ANTILAG` stands), 1 on, 2 off.
static USER: AtomicU8 = AtomicU8::new(0);

/// The settings menu's choice (`None`: the launcher's). Takes effect at the next game tick.
pub fn ask(on: Option<bool>) {
    USER.store(
        match on {
            None => 0,
            Some(true) => 1,
            Some(false) => 2,
        },
        Relaxed,
    );
}

/// The settings menu's choice (`None`: none, the launcher's stands).
pub fn menu_choice() -> Option<bool> {
    match USER.load(Relaxed) {
        1 => Some(true),
        2 => Some(false),
        _ => None,
    }
}

/// Whether Anti-Lag 2 is wanted now: the menu's choice, else the launcher's.
fn wanted() -> bool {
    match USER.load(Relaxed) {
        1 => true,
        2 => false,
        _ => asked(),
    }
}

static MADE: OnceLock<Result<Api, String>> = OnceLock::new();
/// The mode last given to the driver.
static ON: AtomicBool = AtomicBool::new(false);
static WAITS: AtomicU64 = AtomicU64::new(0);
static WAITED_US: AtomicU64 = AtomicU64::new(0);
static REFUSED: AtomicU64 = AtomicU64::new(0);

/// The driver's interface, made at the first tick it is wanted with the host device there.
fn api() -> Option<&'static Api> {
    let made = MADE.get_or_init(|| {
        let made = make();
        match &made {
            Ok(_) => tracing::info!("AMD Anti-Lag 2: on; the update thread waits before each game tick for as long as the driver says (the menu's AMD Anti-Lag 2 or LARP_ANTILAG=0 turns it off)"),
            Err(e) => tracing::info!("AMD Anti-Lag 2: not available: {e}"),
        }
        made
    });
    made.as_ref().ok()
}

fn make() -> Result<Api, String> {
    let host = crate::host::host().ok_or("no host device")?;
    make_on(host.device.as_raw())
}

/// The interface, from the D3D12 device `device` (an `ID3D12Device`).
fn make_on(device: *mut c_void) -> Result<Api, String> {
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
    let name: Vec<u16> = "amdxc64.dll\0".encode_utf16().collect();
    // SAFETY: a terminated name; the module is not loaded by us, only looked up.
    let module = unsafe { GetModuleHandleW(name.as_ptr()) };
    if module.is_null() {
        return Err("no amdxc64.dll in the process: the card's driver is not AMD's".into());
    }
    // SAFETY: a loaded module and a terminated name.
    let create = unsafe { GetProcAddress(module, c"AmdExtD3DCreateInterface".as_ptr().cast()) }
        .ok_or("the AMD driver has no AmdExtD3DCreateInterface (update the driver)")?;
    // SAFETY: the export is of that signature (the SDK's `PFNAmdExtD3DCreateInterface`).
    let create: CreateInterface = unsafe { std::mem::transmute(create) };
    let mut this: *mut c_void = std::ptr::null_mut();
    // SAFETY: the host device as the outer object, the interface's id and a place for it.
    let hr = unsafe { create(device, &IID_ANTILAG, &mut this) };
    if hr != 0 || this.is_null() {
        return Err(format!("the AMD driver has no Anti-Lag 2 interface (0x{:08X}; Adrenalin 24.x or newer has it)", hr as u32));
    }
    // SAFETY: a COM object: its first word is its vtable, IUnknown's three methods then
    // `UpdateAntiLagState`.
    let update: Update = unsafe {
        let slot = *(*(this as *const *const usize)).add(3);
        std::mem::transmute::<usize, Update>(slot)
    };
    let api = Api { this: this as usize, update };
    // As the SDK does: off at first, then the mode asked for.
    let hr = api.set(false);
    if hr != 0 {
        return Err(format!("the AMD driver refused Anti-Lag 2's first state (0x{:08X})", hr as u32));
    }
    Ok(api)
}

/// Whether a frame generator paces the pictures (Anti-Lag 2 then stands aside).
fn generating() -> bool {
    crate::dlssfg::running().is_some() || crate::xefg::on()
}

/// The title's update thread is about to run a game tick, which reads the
/// input: the driver's wait.
pub fn tick_begin() {
    let wanted = wanted();
    // Never wanted yet: the driver's interface is not even made.
    if !wanted && MADE.get().is_none() {
        return;
    }
    let Some(api) = api() else { return };
    let on = wanted && !generating();
    if ON.swap(on, Relaxed) != on {
        let hr = api.set(on);
        if hr != 0 {
            REFUSED.fetch_add(1, Relaxed);
        }
        tracing::info!(
            on,
            "AMD Anti-Lag 2: {}",
            if on {
                "on"
            } else if wanted {
                "off while frame generation runs"
            } else {
                "off (the settings menu)"
            }
        );
    }
    if !on {
        return;
    }
    let _zone = larp_tracy::zone!("Anti-Lag 2: the driver's wait before the game tick");
    let before = Instant::now();
    // S_OK or S_FALSE (1) are both a wait made or not needed.
    let hr = api.call(None);
    if hr != 0 && hr != 1 {
        REFUSED.fetch_add(1, Relaxed);
    }
    let waited_us = before.elapsed().as_micros() as u64;
    WAITS.fetch_add(1, Relaxed);
    WAITED_US.fetch_add(waited_us, Relaxed);
    // Pinga 1.4.2: in the hitch line too (it held frames no slot named).
    crate::host::note_hitch_us(crate::host::HITCH_ANTILAG, waited_us);
}

/// What Anti-Lag 2 did, for the layer's menu and the log.
pub fn status() -> String {
    let wanted = wanted();
    match MADE.get() {
        None if !wanted => "Off.".into(),
        None => "Waiting for the first game tick.".into(),
        Some(Err(e)) => format!("Not available: {e}."),
        Some(Ok(_)) => {
            let waits = WAITS.load(Relaxed);
            let avg = WAITED_US.load(Relaxed).checked_div(waits).unwrap_or(0);
            format!(
                "{}; {waits} waits, {:.2} ms on average, {} refused.",
                if !wanted {
                    "Off"
                } else if ON.load(Relaxed) {
                    "On"
                } else {
                    "Standing aside for frame generation"
                },
                avg as f64 / 1000.0,
                REFUSED.load(Relaxed)
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// On an AMD card: `cargo test -p larp-gpu --lib antilag -- --ignored --nocapture`.
    #[test]
    #[ignore = "needs an AMD card"]
    fn the_driver_gives_the_interface_and_waits() {
        use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
        use windows::Win32::Graphics::Direct3D12::{D3D12CreateDevice, ID3D12Device};
        let mut device: Option<ID3D12Device> = None;
        // SAFETY: the default adapter and a place for the device.
        unsafe { D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut device) }.unwrap();
        let device = device.unwrap();
        let api = make_on(device.as_raw()).unwrap();
        assert_eq!(api.set(true), 0, "on");
        for _ in 0..3 {
            let hr = api.call(None);
            assert!(hr == 0 || hr == 1, "the wait: 0x{:08X}", hr as u32);
        }
        assert_eq!(api.set(false), 0, "off");
        println!("Anti-Lag 2: the driver gave the interface, took on/off and three waits");
    }

    #[test]
    fn the_structure_and_interface_match_the_sdk() {
        assert_eq!(size_of::<ApiData>(), 32);
        assert_eq!(format!("{IID_ANTILAG:?}").to_ascii_lowercase(), "44085fbe-e839-40c5-bf38-0ebc5ab4d0a6");
    }
}
