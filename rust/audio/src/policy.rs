//! App-specific render selection. This WinRT interface is not part of the
//! public Windows SDK. Only the two known IIDs are queried. Any unsupported
//! result leaves the application using session attenuation instead.

use anyhow::{Result, ensure};
use std::ffi::c_void;
use windows::Win32::Media::Audio::{EDataFlow, ERole, eConsole, eMultimedia, eRender};
use windows::Win32::System::WinRT::RoGetActivationFactory;
use windows::core::{HRESULT, HSTRING, IInspectable_Vtbl, Interface};

const CLASS: &str = "Windows.Media.Internal.AudioPolicyConfig";
const PREFIX: &str = r"\\?\SWD#MMDEVAPI#";
const RENDER: &str = "#{e6327cad-dcec-4949-ae8a-991e976a79d2}";

pub fn device_path(id: &str) -> String {
    format!("{PREFIX}{id}{RENDER}")
}

fn valid_render(value: &str) -> bool {
    value.is_empty() || (value.len() < 2048 && value.starts_with(PREFIX)
        && value.to_ascii_lowercase().ends_with(RENDER) && !value.contains('\0'))
}

type Set = unsafe extern "system" fn(*mut c_void, u32, EDataFlow, ERole, *mut c_void) -> HRESULT;
type Get = unsafe extern "system" fn(*mut c_void, u32, EDataFlow, ERole, *mut HSTRING) -> HRESULT;

#[repr(C)]
pub struct PolicyTable {
    base: IInspectable_Vtbl,
    other_methods: [usize; 19],
    set_render: Option<Set>,
    get_render: Option<Get>,
}

windows_core::imp::define_interface!(IPolicyCurrent, PolicyTable, 0xab3d4648_e242_459f_b02f_541c70306324);
windows_core::imp::define_interface!(IPolicyLegacy, PolicyTable, 0x2a59116d_6c4f_45e0_a74f_707e3fef9258);

pub enum Policy {
    Current(IPolicyCurrent),
    Legacy(IPolicyLegacy),
}

impl Policy {
    pub fn get() -> Option<Self> {
        let class = HSTRING::from(CLASS);
        unsafe {
            RoGetActivationFactory::<IPolicyCurrent>(&class).map(Self::Current)
                .or_else(|_| RoGetActivationFactory::<IPolicyLegacy>(&class).map(Self::Legacy)).ok()
        }
    }

    fn parts(&self) -> (*mut c_void, &PolicyTable) {
        match self {
            Self::Current(p) => (p.as_raw(), p.vtable()),
            Self::Legacy(p) => (p.as_raw(), p.vtable()),
        }
    }

    fn role(index: usize) -> Result<ERole> {
        ensure!(index < 2, "Invalid audio role.");
        Ok(if index == 0 { eConsole } else { eMultimedia })
    }

    pub fn read(&self, pid: u32, role: usize) -> Result<String> {
        ensure!(pid != 0, "Invalid application identifier.");
        let (this, table) = self.parts();
        let method = table.get_render.ok_or_else(|| anyhow::anyhow!("No render query interface."))?;
        let mut current = HSTRING::new();
        // SAFETY: the matching WinRT interface returns an owned HSTRING.
        unsafe { method(this, pid, eRender, Self::role(role)?, &mut current).ok()?; }
        let value = current.to_string_lossy();
        ensure!(valid_render(&value), "Unrecognised application render target.");
        Ok(value)
    }

    pub fn set(&self, pid: u32, role: usize, target: &str) -> Result<()> {
        ensure!(pid != 0 && valid_render(target), "Invalid application render target.");
        let (this, table) = self.parts();
        let method = table.set_render.ok_or_else(|| anyhow::anyhow!("No render routing interface."))?;
        let device = HSTRING::from(target);
        // HSTRING is a transparent handle. Ownership remains here for the
        // duration of the call. An empty handle clears the app override.
        let raw = unsafe { std::mem::transmute_copy::<HSTRING, *mut c_void>(&device) };
        unsafe { method(this, pid, eRender, Self::role(role)?, raw).ok()?; }
        Ok(())
    }
}
