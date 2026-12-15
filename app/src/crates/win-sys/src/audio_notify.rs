//! Windows' audio endpoints changing: one came, went, was enabled or
//! disabled (a virtual cable's driver installed or removed), or a default
//! device changed (IMMNotificationClient).

use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::Media::Audio::{
    DEVICE_STATE, DEVICE_STATE_ACTIVE, EDataFlow, ERole, IMMDeviceEnumerator, IMMNotificationClient,
    IMMNotificationClient_Impl, MMDeviceEnumerator, eRender,
};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};
use windows::core::{PCWSTR, implement};

#[implement(IMMNotificationClient)]
struct Client {
    changed: Box<dyn Fn() + Send + Sync>,
    activated: Option<Box<dyn Fn(String) + Send + Sync>>,
}

fn copy_endpoint_id(id: &PCWSTR) -> Option<String> {
    if id.is_null() {
        return None;
    }
    // SAFETY: Windows passes a valid NUL-terminated UTF-16 endpoint ID string
    // for the duration of the IMMNotificationClient callback.
    unsafe { id.to_string() }.ok().filter(|s| !s.is_empty())
}

// Called on Windows' threads, which must not block: callbacks only signal.
impl IMMNotificationClient_Impl for Client_Impl {
    fn OnDeviceStateChanged(&self, id: &PCWSTR, state: DEVICE_STATE) -> windows::core::Result<()> {
        if state == DEVICE_STATE_ACTIVE
            && let Some(cb) = self.activated.as_ref()
            && let Some(ep_id) = copy_endpoint_id(id)
        {
            cb(ep_id);
        }
        (self.changed)();
        Ok(())
    }

    fn OnDeviceAdded(&self, _id: &PCWSTR) -> windows::core::Result<()> {
        (self.changed)();
        Ok(())
    }

    fn OnDeviceRemoved(&self, _id: &PCWSTR) -> windows::core::Result<()> {
        (self.changed)();
        Ok(())
    }

    fn OnDefaultDeviceChanged(&self, flow: EDataFlow, _role: ERole, id: &PCWSTR) -> windows::core::Result<()> {
        if flow == eRender
            && let Some(cb) = self.activated.as_ref()
            && let Some(ep_id) = copy_endpoint_id(id)
        {
            cb(ep_id);
        }
        (self.changed)();
        Ok(())
    }

    // Volume, format, names...: many, and none adds or removes a device
    fn OnPropertyValueChanged(&self, _id: &PCWSTR, _key: &PROPERTYKEY) -> windows::core::Result<()> {
        Ok(())
    }
}

/// Registered while alive. Create and drop it on one thread that has COM
/// initialised ([`crate::audio_policy::ComApartment`]).
pub struct EndpointWatch {
    enumerator: IMMDeviceEnumerator,
    client: IMMNotificationClient,
}

impl EndpointWatch {
    /// `changed` runs on a thread of Windows' for every change; it must
    /// return at once (send on a channel) and never call back into COM
    /// audio interfaces.
    pub fn new(changed: impl Fn() + Send + Sync + 'static) -> windows::core::Result<EndpointWatch> {
        Self::new_inner(Box::new(changed), None)
    }

    /// Like [`Self::new`], additionally invoking `on_render_activated(endpoint_id)`
    /// whenever a render endpoint enters `DEVICE_STATE_ACTIVE` or becomes the
    /// default render device. Both callbacks run on Windows' notification thread
    /// and must never block or call back into COM audio interfaces.
    pub fn new_with_activation(
        changed: impl Fn() + Send + Sync + 'static,
        on_render_activated: impl Fn(String) + Send + Sync + 'static,
    ) -> windows::core::Result<EndpointWatch> {
        Self::new_inner(Box::new(changed), Some(Box::new(on_render_activated)))
    }

    fn new_inner(
        changed: Box<dyn Fn() + Send + Sync>,
        activated: Option<Box<dyn Fn(String) + Send + Sync>>,
    ) -> windows::core::Result<EndpointWatch> {
        // SAFETY: COM is initialised on this thread (the caller's
        // apartment); plain object creation.
        let enumerator: IMMDeviceEnumerator = unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)? };
        let client: IMMNotificationClient = Client { changed, activated }.into();
        // SAFETY: both are live COM objects; the registration is undone in
        // Drop with the same client.
        unsafe { enumerator.RegisterEndpointNotificationCallback(&client)? };
        Ok(EndpointWatch { enumerator, client })
    }
}

impl Drop for EndpointWatch {
    fn drop(&mut self) {
        // SAFETY: the client registered in new on this enumerator
        if let Err(e) = unsafe { self.enumerator.UnregisterEndpointNotificationCallback(&self.client) } {
            tracing::debug!("audio endpoints: unregister failed: HRESULT 0x{:08x}", e.code().0 as u32);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Windows takes the client and gives it back
    #[test]
    fn registers_and_unregisters() {
        let _com = crate::audio_policy::ComApartment::init_mta().unwrap();
        let watch = EndpointWatch::new(|| {}).unwrap();
        drop(watch);
    }
}
