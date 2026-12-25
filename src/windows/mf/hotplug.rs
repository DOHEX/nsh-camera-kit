use std::ffi::c_void;
use std::mem::size_of;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_NOTIFY_ACTION, CM_NOTIFY_ACTION_DEVICEINTERFACEARRIVAL,
    CM_NOTIFY_ACTION_DEVICEINTERFACEREMOVAL, CM_NOTIFY_EVENT_DATA, CM_NOTIFY_FILTER,
    CM_NOTIFY_FILTER_0, CM_NOTIFY_FILTER_0_0, CM_NOTIFY_FILTER_TYPE_DEVICEINTERFACE,
    CM_Register_Notification, CM_Unregister_Notification, CR_SUCCESS, HCMNOTIFICATION,
};
use windows::Win32::Media::KernelStreaming::KSCATEGORY_VIDEO_CAMERA;

const HOTPLUG_DEBOUNCE: Duration = Duration::from_millis(150);

struct Debouncer {
    state: Mutex<DebouncerState>,
    wake: Condvar,
}

#[derive(Default)]
struct DebouncerState {
    dirty: bool,
    stopped: bool,
}

impl Debouncer {
    fn mark_dirty(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !state.stopped {
            state.dirty = true;
            self.wake.notify_all();
        }
    }

    fn stop(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.stopped = true;
        self.wake.notify_all();
    }
}

pub(crate) struct HotplugWatcher {
    registration: HCMNOTIFICATION,
    callback_context: *const Debouncer,
    debouncer: Arc<Debouncer>,
    thread: Option<JoinHandle<()>>,
}

// SAFETY: `HCMNOTIFICATION` is an opaque OS handle unregistered via `CM_Unregister_Notification` on drop, and `callback_context` is an `Arc<Debouncer>` raw pointer freed only after unregistration completes.
unsafe impl Send for HotplugWatcher {}
// SAFETY: `HotplugWatcher` fields are only mutated in `Drop` via `&mut self`.
unsafe impl Sync for HotplugWatcher {}

impl HotplugWatcher {
    pub(crate) fn start(on_change: impl Fn() + Send + Sync + 'static) -> Result<Self, String> {
        let debouncer = Arc::new(Debouncer {
            state: Mutex::new(DebouncerState::default()),
            wake: Condvar::new(),
        });
        let worker_debouncer = debouncer.clone();
        let thread = thread::Builder::new()
            .name("nsh-camera-kit-mf-hotplug".to_owned())
            .spawn(move || debounce_loop(&worker_debouncer, &on_change))
            .map_err(|err| format!("failed to spawn Windows hotplug worker thread: {err}"))?;

        let callback_context = Arc::into_raw(debouncer.clone());
        let filter = CM_NOTIFY_FILTER {
            cbSize: size_of::<CM_NOTIFY_FILTER>() as u32,
            Flags: 0,
            FilterType: CM_NOTIFY_FILTER_TYPE_DEVICEINTERFACE,
            Reserved: 0,
            u: CM_NOTIFY_FILTER_0 {
                DeviceInterface: CM_NOTIFY_FILTER_0_0 {
                    ClassGuid: KSCATEGORY_VIDEO_CAMERA,
                },
            },
        };
        let mut registration = HCMNOTIFICATION::default();
        // SAFETY: Registers a device-interface notification callback whose `callback_context` remains alive until after `CM_Unregister_Notification` returns in `Drop`.
        let status = unsafe {
            CM_Register_Notification(
                &filter,
                Some(callback_context.cast::<c_void>()),
                Some(cm_notify_callback),
                &mut registration,
            )
        };
        if status != CR_SUCCESS {
            // SAFETY: Registration failed so no OS callback can access `callback_context`; reclaim the `Arc` allocation.
            unsafe {
                drop(Arc::from_raw(callback_context));
            }
            debouncer.stop();
            let _ = thread.join();
            return Err(format!(
                "CM_Register_Notification failed with CONFIGRET({})",
                status.0
            ));
        }

        Ok(Self {
            registration,
            callback_context,
            debouncer,
            thread: Some(thread),
        })
    }
}

impl Drop for HotplugWatcher {
    fn drop(&mut self) {
        // SAFETY: `CM_Unregister_Notification` waits for any in-flight callback to finish before returning.
        unsafe {
            let _ = CM_Unregister_Notification(self.registration);
        }
        // SAFETY: No OS callback can fire after `CM_Unregister_Notification` returns; reclaim the raw `Arc`.
        unsafe {
            drop(Arc::from_raw(self.callback_context));
        }
        self.debouncer.stop();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

unsafe extern "system" fn cm_notify_callback(
    _hnotify: HCMNOTIFICATION,
    context: *const c_void,
    action: CM_NOTIFY_ACTION,
    _eventdata: *const CM_NOTIFY_EVENT_DATA,
    _eventdatasize: u32,
) -> u32 {
    if context.is_null() {
        return 0;
    }
    if action == CM_NOTIFY_ACTION_DEVICEINTERFACEARRIVAL
        || action == CM_NOTIFY_ACTION_DEVICEINTERFACEREMOVAL
    {
        // SAFETY: `context` was created with `Arc::into_raw` and remains alive until after `CM_Unregister_Notification`.
        let debouncer = unsafe { &*context.cast::<Debouncer>() };
        debouncer.mark_dirty();
    }
    0
}

fn debounce_loop(debouncer: &Debouncer, on_change: &(dyn Fn() + Send + Sync)) {
    let mut state = debouncer
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    loop {
        while !state.dirty && !state.stopped {
            state = debouncer
                .wake
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        if state.stopped {
            break;
        }
        state.dirty = false;
        loop {
            let (next, timeout) = debouncer
                .wake
                .wait_timeout(state, HOTPLUG_DEBOUNCE)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state = next;
            if state.stopped {
                return;
            }
            if state.dirty {
                state.dirty = false;
                continue;
            }
            if timeout.timed_out() {
                break;
            }
        }
        drop(state);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(on_change));
        state = debouncer
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
    }
}
